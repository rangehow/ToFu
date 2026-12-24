//! Ordinary attended Turn -> resident publication tool -> immutable HTTP download.
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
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
        let receive = || {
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
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            (request, parsed)
        };
        let reply = |request: &mut BufReader<TcpStream>, delta: Value, end: &str| {
            let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":end}],
                "usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}});
            let stream = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            write!(
                request.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len()
            )
            .unwrap();
        };

        let (mut req0, body0) = receive();
        let eager = body0["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "publish_response_file")
        });
        let (mut publish_req, first_body) = if eager {
            (req0, body0)
        } else {
            assert!(
                body0["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|t| t["function"]["name"] == "search_tools")
                        && tools.iter().any(|t| t["function"]["name"] == "execute")
                }),
                "missing search_tools/execute gateway on Round-0 wire: {body0}"
            );
            reply(
                &mut req0,
                json!({"tool_calls":[{
                    "index":0,"id":"search-publish-file","type":"function",
                    "function":{"name":"search_tools","arguments":"{\"query\":\"publish_response_file\"}"}
                }]}),
                "tool_calls",
            );
            receive()
        };
        created.send(first_body).unwrap();
        reply(
            &mut publish_req,
            json!({"tool_calls":[
                {"index":0,"id":"publish-good","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"result.txt\"}"}},
                {"index":1,"id":"publish-link","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"outside.txt\"}"}},
                {"index":2,"id":"publish-shared-inode","type":"function","function":{"name":"publish_response_file","arguments":"{\"path\":\"shared-inode.txt\"}"}}
            ]}),
            "tool_calls",
        );
        let (mut final_req, second_body) = receive();
        created.send(second_body).unwrap();
        reply(
            &mut final_req,
            json!({"content":"Published result.txt. The other files could not be published.\n[END_TURN: done]"}),
            "stop",
        );
    });

    let log_path = root.join("publish-resident.stderr");
    let state_path = root.join("data/execution-service.json");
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
            .env("TOFU_TEST_GUIDANCE_STATE", &state_path)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state_path, &log_path);
    let next = |phase| {
        received
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "waiting for provider {phase}: {error}: {}",
                    std::fs::read_to_string(&log_path).unwrap()
                )
            })
    };
    let first = next("tool call");
    let discovered_via_wire = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "publish_response_file");
    let discovered_via_search = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "search-publish-file")
        .and_then(|m| m["content"].as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|doc| doc["items"].as_array().cloned())
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item["name"] == "publish_response_file")
        });
    assert!(
        discovered_via_wire || discovered_via_search,
        "publish_response_file must be advertised eagerly or discoverable via search_tools: {first}"
    );
    let second = next("tool receipt");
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
    wait_for_resident_attempt(&client, attempt_id, &mut resident, &log_path);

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
