//! Video-only Turn admission and the resulting native Gemini request.
use super::*;
use tofu_storage_client::{KnownCredentialRedactor, StorageV2Client};

#[test]
fn native_owned_video_turn_reaches_gemini_on_tofudb() {
    let root = scratch("owned-video-tofudb");
    let authority = authority_with_database(Some(Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ))));
    let connection = json!({
        "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    assert_video_request(root, connection, None);
}

#[test]
fn native_owned_video_turn_reaches_gemini_on_sqlite() {
    let root = scratch("owned-video-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    assert_video_request(root, connection, Some(&sidecar));
}

fn assert_video_request(
    root: PathBuf,
    connection: Value,
    sidecar: Option<&manual_compaction_sql::Sidecar>,
) {
    let storage_config = root.join("resident-storage.json");
    std::fs::write(&storage_config, connection.to_string()).unwrap();
    let client =
        StorageV2Client::new(tofu_storage_client::read_connection_file(&storage_config).unwrap())
            .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let config_root = root.join("data/config");
    std::fs::create_dir_all(&config_root).unwrap();
    std::fs::write(config_root.join("server_config.json"), "{}").unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let model_url = format!("http://{}", provider.local_addr().unwrap());
    let model = json!({"creator_id":"local","model_id":"test-video"});
    let catalog = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local fixture"}],
        "models":[{"creator_id":"local","model_id":"test-video","display_name":"Video fixture",
            "capabilities":["text","video"],"context_window":128000}],
        "providers":[{"provider_id":"local","name":"Local fixture","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"local","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local","provider_access_id":"local","base_url":model_url,
            "protocol":"gemini_native","priority":1,"enabled":true}],
        "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity",
            "enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[model]},"quota_policy":{}}],
        "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed","model":model,
            "capabilities":["text","video"],"context_window":128000,"enabled":true,"stale":false,"priority":1}],
        "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local",
            "wire_model_id":"fixture-video-wire","priority":1,"max_output_tokens":2048,
            "identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[],
    });
    let settings = json!({
        "owner_user_id":1,"tenant_id":"","expected_revision":0,"document":catalog,"updated_at":11.0,
    });
    if let Some(sidecar) = sidecar {
        sidecar.seed("model_routing.commit", settings, "owned-video-model");
    } else {
        client
            .command(
                "model_routing.commit",
                settings.as_object(),
                Some("owned-video-model"),
                None,
            )
            .unwrap();
    }

    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    let mut bytes = vec![0; 2048];
    bytes[..12].copy_from_slice(b"\0\0\0\x18ftypisom");
    let upload_video = |bytes: &[u8]| {
        let mut upload = b"--video-test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n".to_vec();
        upload.extend_from_slice(bytes);
        upload.extend_from_slice(b"\r\n--video-test--\r\n");
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket, "POST /api/v4/videos/upload HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=video-test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", upload.len()).unwrap();
        socket.write_all(&upload).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let uploaded: Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        let attachment = uploaded["data"]["attachment"].clone();
        assert_eq!(attachment["kind"], "video");
        attachment
    };
    let attachment = upload_video(&bytes);
    let mut replacement_bytes = bytes.clone();
    replacement_bytes[12] = 7;
    let replacement = upload_video(&replacement_bytes);
    let id = attachment["attachmentId"].as_str().unwrap();
    let submit = |command: &str, id: &str| {
        request_with_body(
        server.address, "POST", "/api/v4/conversations/video-turn/turns", None,
        &json!({"commandId":command,"conversation":{"allowCreate":true},
            "message":{"text":"","videos":[{"kind":"video","attachmentId":id,"sourceUrl":"file:///forged.mp4"}]},
            "config":{"model":"local/test-video"}}).to_string(),
    )
    };
    let missing = submit("missing-video", "missing-video");
    assert!(missing.starts_with("HTTP/1.1 409 "), "{missing}");
    let reply = submit("owned-video", id);
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    let reply: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    let projection = &reply["data"]["submittedTurn"]["projection"]["videos"][0];
    assert_eq!(projection["sourceUrl"], attachment["sourceUrl"]);
    assert_eq!(projection["sizeBytes"], bytes.len());
    let mut attempt = reply["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn = reply["data"]["turn"]["turnId"].as_str().unwrap();
    let submitted = reply["data"]["submittedTurn"]["turnId"].as_str().unwrap();
    let regenerate = format!("/api/v4/conversations/video-turn/turns/{turn}/attempts");
    let draft = format!("/api/v4/media/attachments/{id}?draft=1");
    assert!(request(server.address, "DELETE", &draft).starts_with("HTTP/1.1 409 "));

    let (provider_tx, provider_rx) = mpsc::channel();
    let peer = thread::spawn(move || {
        for _ in 0..4 {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let mut first = String::new();
            wire.read_line(&mut first).unwrap();
            assert!(
                first.contains("fixture-video-wire:streamGenerateContent"),
                "{first}"
            );
            let mut length = None;
            loop {
                let mut line = String::new();
                assert_ne!(wire.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(raw.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            wire.read_exact(&mut body).unwrap();
            provider_tx
                .send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let frame = json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"Video received"}]},
                "finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":2,"totalTokenCount":22}});
            let stream = format!("data: {frame}\n\n");
            write!(wire.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len()).unwrap();
        }
    });
    let log_path = root.join("resident-video.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
        address: server.address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let prefix = "AAAAGGZ0eXBpc29t";
    let zero_bytes = bytes.len() - 12;
    let padding = "A".repeat(zero_bytes.div_ceil(3) * 4 - 1);
    for step in 0..4 {
        checkpoint_continue::wait_for_resident_attempt(&client, &attempt, &mut resident, &log_path);
        let wire = provider_rx.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let parts = &wire["contents"][0]["parts"];
        let expected = match step {
            2 => {
                json!([{"inlineData":{"mimeType":"video/mp4","data":format!("{prefix}BwAA{}=", &padding[4..])}}])
            }
            3 => json!([{"text":"Edited without videos"}]),
            _ => {
                json!([{"inlineData":{"mimeType":"video/mp4","data":format!("{prefix}{padding}=")}}])
            }
        };
        // The wire request now prepends a <tool_catalog_delta> text part when
        // the tool catalog changed since the frozen schemas; the attachment
        // parts themselves must still arrive exactly as expected.
        let actual_parts: Vec<Value> = parts
            .as_array()
            .expect("provider parts")
            .iter()
            .filter(|part| {
                !part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains("<tool_catalog_delta>"))
            })
            .cloned()
            .collect();
        assert_eq!(Value::Array(actual_parts), expected);
        assert!(!wire.to_string().contains("file:///forged.mp4"));
        if step == 3 {
            break;
        }

        let prior =
            tofu_core_rs::engine::storage_v2::read_turn_record(&client, 1, "video-turn", turn)
                .unwrap();
        let parent =
            tofu_core_rs::engine::storage_v2::read_turn_record(&client, 1, "video-turn", submitted)
                .unwrap();
        let input = match step {
            0 => json!({"content":"", "videos":[projection],
                       "contextSnapshot":{"blockId":"turn-context","snapshot":{}}}),
            1 => {
                json!({"content":"", "videos":[{"kind":"video","attachmentId":replacement["attachmentId"],
                       "sourceUrl":"file:///forged.mp4","videoDigest":"forged"}]})
            }
            _ => json!({"content":"Edited without videos","videos":[]}),
        };
        let body = json!({
            "commandId":format!("video-regenerate-{step}"),"operation":"regenerate",
            "config":{"model":"local/test-video"},
            "expectedProjectionRevision":prior["projectionRevision"],
            "expectedInputProjectionRevision":parent["projectionRevision"],"inputUpdate":input,
        });
        let send = |body: Value| {
            request_with_body(server.address, "POST", &regenerate, None, &body.to_string())
        };
        if step == 1 {
            let mut missing = body.clone();
            missing["commandId"] = json!("video-edit-missing");
            missing["inputUpdate"]["videos"][0]["attachmentId"] = json!("missing-video");
            knowledge_batch_upload::json_response(&send(missing), 409);
            let mut stale = body.clone();
            stale["commandId"] = json!("video-edit-stale");
            stale["expectedInputProjectionRevision"] = json!(0);
            knowledge_batch_upload::json_response(&send(stale), 409);
        }
        let admitted = knowledge_batch_upload::json_response(&send(body), 200);
        attempt = admitted["data"]["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    peer.join().unwrap();
}
