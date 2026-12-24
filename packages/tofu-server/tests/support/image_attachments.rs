//! Ordinary image-only composer admission through both real storage authorities.
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x04\0\0\0\xb5\x1c\x0c\x02\0\0\0\x0bIDAT\x78\xda\x63\x64\xf8\x0f\0\x01\x05\x01\x01\x27\x18\xe3\x66\0\0\0\0IEND\xae\x42\x60\x82";
const REPLACEMENT_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAARdEVYdFRpdGxlAFJlcGxhY2VtZW50rVYY/QAAAABJRU5ErkJggg==";

#[test]
fn native_image_turn_retains_owned_knowledge_source_in_tofu_db() {
    let root = scratch("image-draft-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection = json!({
        "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    assert_owned_image_turn(&server, &root, &connection);
}

#[test]
fn native_image_turn_retains_owned_knowledge_source_in_sqlite() {
    let root = scratch("image-draft-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    assert_owned_image_turn(&server, &root, &connection);
}

fn assert_owned_image_turn(server: &RunningServer, root: &Path, connection: &Value) {
    let upload = |bytes: &[u8], expected_status: u16| {
        let mut body = b"--image-draft\r\nContent-Disposition: form-data; name=\"file\"; filename=\"example.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--image-draft--\r\n");
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        write!(socket,
            "POST /api/v4/media/attachments HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=image-draft\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
        ).unwrap();
        socket.write_all(&body).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {expected_status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let first = upload(PNG_BYTES, 200);
    let attachment = &first["data"]["attachment"];
    assert_eq!(attachment["kind"], "image");
    assert_eq!(attachment["mimeType"], "image/png");
    assert_eq!(attachment["sizeBytes"], PNG_BYTES.len());
    assert_eq!(first["data"]["duplicate"], false);
    let repeat = upload(PNG_BYTES, 200);
    assert_eq!(repeat["data"]["duplicate"], true);
    assert_eq!(&repeat["data"]["attachment"], attachment);
    assert_eq!(
        upload(b"<svg/>", 415)["code"],
        "attachment_format_unsupported"
    );

    let source = attachment["sourceUrl"].as_str().unwrap();
    let content = request_with_body_bytes(server.address, "GET", source, None, "");
    let body_start = content
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 4;
    let header = String::from_utf8_lossy(&content[..body_start]).to_ascii_lowercase();
    assert!(header.starts_with("http/1.1 200 "));
    assert!(header.contains("content-type: image/png\r\n"));
    assert!(header.contains("x-content-type-options: nosniff\r\n"));
    assert_eq!(&content[body_start..], PNG_BYTES);

    let delete = format!(
        "/api/v4/media/attachments/{}?draft=1",
        attachment["attachmentId"].as_str().unwrap()
    );
    assert!(request(server.address, "DELETE", &delete).starts_with("HTTP/1.1 200 "));
    assert!(request(server.address, "GET", source).starts_with("HTTP/1.1 404 "));

    let fresh = upload(PNG_BYTES, 200);
    let attachment = &fresh["data"]["attachment"];
    let id = attachment["attachmentId"].as_str().unwrap();
    let send = |command: &str, images: Value, status: u16| {
        let response = request_with_body(
            server.address,
            "POST",
            "/api/v4/conversations/owned-image/turns",
            None,
            &json!({
                "commandId":command,"message":{"text":"","images":images},
                "conversation":{"allowCreate":true},"config":{"model":"gpt-4.1"},
            })
            .to_string(),
        );
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    send(
        "missing-source",
        json!([{"kind":"image","attachmentId":"missing-image"}]),
        409,
    );
    let input = json!([
        {"kind":"image","attachmentId":id,"sourceUrl":"file:///forged.png","imageDigest":"forged"},
        {"kind":"image","attachmentId":id},
    ]);
    let admitted = send("owned-image", input.clone(), 200);
    let images = admitted["data"]["submittedTurn"]["projection"]["images"]
        .as_array()
        .unwrap();
    assert_eq!(images.len(), 2);
    assert_eq!(images[0], images[1]);
    let stored = &images[0];
    assert_eq!(stored["attachmentId"], id);
    assert_eq!(stored["sourceUrl"], attachment["sourceUrl"]);
    assert_eq!(
        stored["imageDigest"],
        "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460"
    );
    assert!(stored.get("base64").is_none());
    let retry = send("owned-image", input, 200);
    assert_eq!(retry["data"]["attempt"], admitted["data"]["attempt"]);
    let delete = format!("/api/v4/media/attachments/{id}?draft=1");
    assert!(request(server.address, "DELETE", &delete).starts_with("HTTP/1.1 409 "));
    let mut replacement = PNG_BYTES[..PNG_BYTES.len() - 12].to_vec();
    replacement.extend_from_slice(b"\0\0\0\x11tEXtTitle\0Replacement\xadV\x18\xfd");
    replacement.extend_from_slice(&PNG_BYTES[PNG_BYTES.len() - 12..]);
    let replacement = upload(&replacement, 200);
    let replacement_id = replacement["data"]["attachment"]["attachmentId"]
        .as_str()
        .unwrap();
    assert_ne!(replacement_id, id);
    assert_resident_image_requests(server, root, connection, &admitted["data"], replacement_id);
    let delete = format!("/api/v4/media/attachments/{replacement_id}?draft=1");
    assert!(request(server.address, "DELETE", &delete).starts_with("HTTP/1.1 409 "));
}

fn assert_resident_image_requests(
    server: &RunningServer,
    root: &Path,
    connection: &Value,
    admitted: &Value,
    replacement_id: &str,
) {
    let storage_config = root.join("resident-storage.json");
    std::fs::write(&storage_config, connection.to_string()).unwrap();
    let client =
        StorageV2Client::new(tofu_storage_client::read_connection_file(&storage_config).unwrap())
            .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, received) = mpsc::channel();
    let provider = thread::spawn(move || {
        for _ in 0..4 {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                wire.read_line(&mut line).unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
                if line.is_empty() || line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length.unwrap()];
            wire.read_exact(&mut body).unwrap();
            sent.send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let delta = json!({
                "choices":[{"index":0,"delta":{"content":"Image received"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":20,"completion_tokens":2},
            });
            let stream = format!("data: {delta}\n\ndata: [DONE]\n\n");
            write!(wire.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len(),
            ).unwrap();
        }
    });
    let log_path = root.join("resident-image.stderr");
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
    let turn = admitted["turn"]["turnId"].as_str().unwrap();
    let submitted_turn = admitted["submittedTurn"]["turnId"].as_str().unwrap();
    let attempt_path = format!("/api/v4/conversations/owned-image/turns/{turn}/attempts");
    let mut attempt = admitted["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    for index in 0..4 {
        checkpoint_continue::wait_for_resident_attempt(&client, &attempt, &mut resident, &log_path);
        let request = received.recv_timeout(HTTP_RESPONSE_TIMEOUT).unwrap();
        let user = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["role"] == "user")
            .unwrap();
        let image = json!({"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG_BASE64}")}});
        let expected = match index {
            2 => {
                json!([{"type":"image_url","image_url":{"url":format!("data:image/png;base64,{REPLACEMENT_PNG_BASE64}")}}])
            }
            3 => json!("Edited without images"),
            _ => json!([image, image]),
        };
        // The wire request now prepends a <tool_catalog_delta> text part when
        // the tool catalog changed since the frozen schemas; the image parts
        // themselves must still arrive exactly as expected.
        let mut actual_content = user["content"].clone();
        if let Some(parts) = actual_content.as_array() {
            actual_content = Value::Array(
                parts
                    .iter()
                    .filter(|part| {
                        !part
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| text.contains("<tool_catalog_delta>"))
                    })
                    .cloned()
                    .collect(),
            );
        } else if let Some(text) = actual_content.as_str() {
            if let Some(end) = text.find("</tool_catalog_delta>") {
                actual_content = Value::String(
                    text[end + "</tool_catalog_delta>".len()..]
                        .trim_start_matches('\n')
                        .to_owned(),
                );
            }
        }
        assert_eq!(actual_content, expected);
        assert!(!request.to_string().contains("file:///forged.png"));
        if index < 3 {
            let previous =
                tofu_core_rs::engine::storage_v2::read_turn_record(&client, 1, "owned-image", turn)
                    .unwrap();
            let mut command = json!({
                "commandId":format!("image-regenerate-{index}"),"operation":"regenerate",
                "config":{"model":"gpt-4.1"},
                "expectedProjectionRevision":previous["projectionRevision"],
            });
            if index > 0 {
                let submitted = tofu_core_rs::engine::storage_v2::read_turn_record(
                    &client,
                    1,
                    "owned-image",
                    submitted_turn,
                )
                .unwrap();
                command["expectedInputProjectionRevision"] =
                    submitted["projectionRevision"].clone();
                command["inputUpdate"] = if index == 1 {
                    json!({"content":"","images":[{"kind":"image","attachmentId":replacement_id,
                        "sourceUrl":"file:///forged.png","imageDigest":"forged"}]})
                } else {
                    json!({"content":"Edited without images","images":[]})
                };
                if index == 1 {
                    let mut missing = command.clone();
                    missing["commandId"] = json!("missing-edit-image");
                    missing["inputUpdate"]["images"][0]["attachmentId"] = json!("missing-image");
                    let response = request_with_body(
                        server.address,
                        "POST",
                        &attempt_path,
                        None,
                        &missing.to_string(),
                    );
                    assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
                    let mut stale = command.clone();
                    stale["commandId"] = json!("stale-edit-image");
                    stale["expectedInputProjectionRevision"] = json!(0);
                    let response = request_with_body(
                        server.address,
                        "POST",
                        &attempt_path,
                        None,
                        &stale.to_string(),
                    );
                    assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
                }
            }
            let reply = request_with_body(
                server.address,
                "POST",
                &attempt_path,
                None,
                &command.to_string(),
            );
            assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
            let body: Value =
                serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
            attempt = body["data"]["attempt"]["attemptId"]
                .as_str()
                .unwrap()
                .to_owned();
        }
    }
    provider.join().unwrap();
}

#[test]
fn image_only_submission_is_refused_by_native_route_with_tofu_db() {
    let root = scratch("image-only-submit-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    assert_image_submission_refusal(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
    );
}

#[test]
fn image_only_submission_is_refused_by_native_route_with_sqlite() {
    let root = scratch("image-only-submit-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    assert_image_submission_refusal(
        &root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
}

fn assert_image_submission_refusal(root: &Path, connection: Value) {
    let server = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    let body = json!({
        "commandId":"image-only-send",
        "message":{"text":"","images":[{
            "base64":PNG_BASE64,
            "mediaType":"image/png",
        }]},
        "conversation":{"allowCreate":true},
        "config":{"model":"gpt-4.1"},
    })
    .to_string();
    let response = request_with_body(
        server.address,
        "POST",
        "/api/v4/conversations/image-only/turns",
        None,
        &body,
    );
    assert!(response.starts_with("HTTP/1.1 501 "), "{response}");
    let (_, payload) = response.split_once("\r\n\r\n").unwrap();
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["code"], "execution_operation_unsupported");
}

#[test]
fn persisted_turn_png_preview_is_owner_and_revision_scoped_with_tofu_db() {
    let root = scratch("image-preview-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_owner(Some(database.clone()), 1);
    let foreign = authority_with_owner(Some(database), 2);
    let seed = |authority: &FakeAuthority, user_id, conversation, turn| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            authority.port,
            TOKEN.as_bytes(),
            user_id,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
            .command(
                "conversation.create",
                json!({"user_id":user_id,"conv_id":conversation}).as_object(),
                Some(conversation),
                None,
            )
            .unwrap();
        let payload = settled_png(user_id, conversation, turn);
        client
            .command("turn.append_settled", payload.as_object(), Some(turn), None)
            .unwrap()
    };
    let own = seed(&owner, 1, "conv-1", "owned-image");
    seed(&foreign, 2, "conv_w5", "foreign-image");
    check_preview(
        &root,
        json!({
            "host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
        &own,
    );
}

#[test]
fn persisted_turn_png_preview_is_owner_and_revision_scoped_with_sqlite() {
    let root = scratch("image-preview-sqlite");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    sql.seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":"conv-1"}),
        "conv-1",
    );
    sql.seed(
        "conversation.create",
        json!({"user_id":2,"conv_id":"conv_w5"}),
        "conv_w5",
    );
    let own = sql.seed(
        "turn.append_settled",
        settled_png(1, "conv-1", "owned-image"),
        "owned-image",
    );
    sql.seed(
        "turn.append_settled",
        settled_png(2, "conv_w5", "foreign-image"),
        "foreign-image",
    );
    check_preview(
        &root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        &own,
    );
}

fn settled_png(owner: u64, conversation: &str, turn: &str) -> Value {
    json!({
        "user_id":owner, "conversation_id":conversation, "turn_id":turn,
        "command_id":turn, "actor":"human", "kind":"input",
        "projection":{"content":"","images":[{"base64":PNG_BASE64,"mediaType":"image/png"}]},
    })
}

fn check_preview(root: &Path, connection: Value, own: &Value) {
    let revision = own["turn"]["projectionRevision"].as_u64().unwrap();
    let server = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    let url = |index, revision| {
        format!(
            "/api/v4/conversations/conv-1/turns/owned-image/images/{index}?projectionRevision={revision}&ownerScope=522fa7558dd7a0475b345859"
        )
    };
    let preview = request_with_body_bytes(server.address, "GET", &url(0, revision), None, "");
    assert!(
        preview.starts_with(b"HTTP/1.1 200 "),
        "{}",
        String::from_utf8_lossy(&preview)
    );
    let boundary = preview
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    let (headers, body) = preview.split_at(boundary + 4);
    let headers = String::from_utf8_lossy(headers).to_ascii_lowercase();
    assert!(headers.contains("content-type: image/png\r\n"));
    assert!(body.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(request(server.address, "GET", &url(0, revision + 1)).starts_with("HTTP/1.1 409 "));
    assert!(request(server.address, "GET", &url(1, revision)).starts_with("HTTP/1.1 404 "));
    // Both scope values are for the requesting owner. A valid fence for the
    // conversation name alone cannot read the other owner's row.
    let foreign = "/api/v4/conversations/conv_w5/turns/foreign-image/images/0?projectionRevision=1&ownerScope=104a034cec8a9585ee0f250a";
    assert!(request(server.address, "GET", foreign).starts_with("HTTP/1.1 404 "));
}
