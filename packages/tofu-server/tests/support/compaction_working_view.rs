//! Exercise actual resident compaction publication and an authenticated cold successor.
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const OWNER_KEY: &str = "tofu_live_compaction_working_view";
const CONVERSATION: &str = "owned-compaction-working-view";
#[test]
fn native_compaction_working_view_survives_resident_restart() {
    exercise_compaction_view(false);
}

#[test]
fn sqlite_native_compaction_working_view_survives_resident_restart() {
    exercise_compaction_view(true);
}

fn exercise_compaction_view(sqlite: bool) {
    let root = scratch("compaction-working-view");
    let owner = 2;
    let sqlite_authority = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native_authority = (!sqlite).then(|| {
        authority_with_owner(
            Some(Arc::new(Mutex::new(
                AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
            ))),
            owner,
        )
    });
    let authority = sqlite_authority
        .as_ref()
        .map(|sidecar| &sidecar.authority)
        .or(native_authority.as_ref())
        .unwrap();
    let connection = if sqlite {
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
               "port":authority.port,"token":TOKEN,"ownerId":owner})
    } else {
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"tenantId":1,"ownerId":owner})
    };
    let connection_path = root.join("resident-storage.json");
    std::fs::write(&connection_path, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&connection_path).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sidecar) = &sqlite_authority {
            sidecar.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let wallet = "resident-working-view-owner";
    let account = seed(
        "tenant.user.create",
        json!({
            "user_id":wallet,"email":"working-view-owner@example.test","password_hash":"fixture",
            "display_name":"Working View Owner","role":"user","created_at":100,
        }),
        "create-resident-working-view-owner",
    );
    assert_eq!(account["owner_user_id"], owner);
    seed(
        "credential.create",
        json!({
            "owner_user_id":owner,"account_user_id":wallet,"tenant_id":"","credential_id":"working-view-key",
            "name":"Compaction working view","prefix":"tofu_live_","scopes":["conversations","chat"],
            "secret_hash":format!("{:x}",Sha256::digest(OWNER_KEY)),
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
        }),
        "working-view-key",
    );
    seed(
        "conversation.create",
        json!({
            "user_id":owner, "conv_id":CONVERSATION,"settings":{"model":"gpt-4.1"},
        }),
        "create-working-view-conversation",
    );
    for (index, actor) in ["human", "assistant", "human", "assistant"]
        .into_iter()
        .enumerate()
    {
        let id = format!("prior-{index}");
        let source = if index == 0 {
            "Prior owner history sentinel"
        } else {
            "Prior settled history"
        };
        let content = if index == 0 {
            format!("{source} {index}: {}", "settled evidence ".repeat(2500))
        } else {
            format!("{source} {index}")
        };
        seed(
            "turn.append_settled",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"command_id":id,"turn_id":id,
                "actor":actor,"projection":{"content":content},
            }),
            &id,
        );
    }

    let api = start_server_at_connection(root.clone(), connection.clone(), |_, cmd| {
        cmd.env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", owner.to_string());
    });
    let post = |path: &str, value: Value| {
        json_response(
            &request_with_body(
                api.address,
                "POST",
                path,
                Some(OWNER_KEY),
                &value.to_string(),
            ),
            200,
        )
    };
    // The resident accepts a context budget from trusted dispatch. A
    // public Turn cannot set its own model context capacity.
    let pair = seed(
        "turn.create_pair",
        json!({
            "conversation_id":CONVERSATION,"user_id":owner,"command_id":"trusted-working-view-turn",
            "parent_turn_id":"prior-3","input_projection":{"content":"Please write the next reply."},
            "config":{"model":"gpt-4.1","contextWindow":8000,"maxTokens":200},
        }),
        "trusted-working-view-turn",
    );
    let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    tofu_core_rs::engine::storage_v2::dispatch_attempt_worker(
        &client,
        owner,
        attempt,
        now,
        "trusted-working-view-dispatch",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, requests) = mpsc::channel();
    let serving = thread::spawn(move || {
        let mut replies = 0;
        loop {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut size = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = length.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            let payload: Value = serde_json::from_slice(&body).unwrap();
            let summary_request =
                request_contains(&payload, "Summarize the following conversation segment:");
            sender.send(payload).unwrap();
            let text = if summary_request {
                "Condensed owner history"
            } else {
                "Reply after the automatic summary"
            };
            let event = json!({
                "choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":15,"completion_tokens":5},
            });
            let sse = format!("data: {event}\n\ndata: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",sse.len()).unwrap();
            if !summary_request {
                replies += 1;
                if replies == 2 {
                    break;
                }
            }
        }
    });
    let state = root.join("data/execution-service.json");
    let log_path = root.join("resident.stderr");
    let spawn = || RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let mut worker = spawn();
    wait_for_resident_ready(&mut worker, &state, &log_path);
    wait_for_resident_attempt(&client, attempt, &mut worker, &log_path);
    let checkpoint = client
        .query(
            "model_continuation.get",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"lane_id":"main",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        !checkpoint.is_null(),
        "the settled Turn should install the compressed view"
    );
    assert_eq!(checkpoint["turns"][0][0], pair["turn"]["turnId"]);
    assert_eq!(
        checkpoint["messages"].as_array().unwrap()[0]["content"],
        "Condensed owner history"
    );
    let canonical = client
        .query(
            "turn.get",
            json!({
                "user_id":owner,"conversation_id":CONVERSATION,"turn_id":"prior-0",
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(canonical["projection"]["content"]
        .as_str()
        .unwrap()
        .contains("Prior owner history sentinel"));

    drop(worker);
    let next = post(
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        json!({
            "commandId":"cold-working-view-reply","parentTurnId":pair["turn"]["turnId"],
            "message":"Follow up after restart.",
            "config":{"model":"gpt-4.1","maxTokens":200},
        }),
    );
    let next_attempt = next["data"]["attempt"]["attemptId"].as_str().unwrap();
    worker = spawn();
    wait_for_resident_ready(&mut worker, &state, &log_path);
    wait_for_resident_attempt(&client, next_attempt, &mut worker, &log_path);
    serving.join().unwrap();
    let observed: Vec<_> = requests.try_iter().collect();
    let model_messages: Vec<_> = observed.iter().map(|call| &call["messages"]).collect();
    assert!(
        request_contains(&observed[0], "Prior owner history sentinel"),
        "{model_messages:?}"
    );
    assert_eq!(
        observed.len(),
        3,
        "expected the summary and the verified replies: {model_messages:?}"
    );
    assert!(request_contains(
        &observed[0],
        "Summarize the following conversation segment:"
    ));
    assert!(request_contains(&observed[1], "Condensed owner history"));
    assert!(request_contains(&observed[2], "Condensed owner history"));
    assert!(request_contains(
        &observed[2],
        "Reply after the automatic summary"
    ));
    assert!(request_contains(&observed[2], "Follow up after restart."));
    assert!(!request_contains(
        &observed[2],
        "Prior owner history sentinel"
    ));
}

fn request_contains(payload: &Value, text: &str) -> bool {
    payload["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains(text))
        })
    })
}
