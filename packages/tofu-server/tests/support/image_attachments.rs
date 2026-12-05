//! Ordinary image-only composer admission through both real storage authorities.
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x04\0\0\0\xb5\x1c\x0c\x02\0\0\0\x0bIDAT\x78\xda\x63\x64\xf8\x0f\0\x01\x05\x01\x01\x27\x18\xe3\x66\0\0\0\0IEND\xae\x42\x60\x82";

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
    assert_owned_image_turn(&start_server_at_connection(root, connection, |_, _| {}));
}

#[test]
fn native_image_turn_retains_owned_knowledge_source_in_sqlite() {
    let root = scratch("image-draft-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    assert_owned_image_turn(&start_server_at_connection(root, connection, |_, _| {}));
}

fn assert_owned_image_turn(server: &RunningServer) {
    let upload = |bytes: &[u8], expected_status: u16| {
        let mut body = b"--image-draft\r\nContent-Disposition: form-data; name=\"file\"; filename=\"example.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--image-draft--\r\n");
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket.set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT)).unwrap();
        write!(socket,
            "POST /api/v4/media/attachments HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=image-draft\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
        ).unwrap();
        socket.write_all(&body).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {expected_status} ")), "{response}");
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
    assert_eq!(upload(b"<svg/>", 415)["code"], "attachment_format_unsupported");

    let source = attachment["sourceUrl"].as_str().unwrap();
    let content = request_with_body_bytes(server.address, "GET", source, None, "");
    let body_start = content.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap() + 4;
    let header = String::from_utf8_lossy(&content[..body_start]).to_ascii_lowercase();
    assert!(header.starts_with("http/1.1 200 "));
    assert!(header.contains("content-type: image/png\r\n"));
    assert!(header.contains("x-content-type-options: nosniff\r\n"));
    assert_eq!(&content[body_start..], PNG_BYTES);

    let delete = format!("/api/v4/media/attachments/{}?draft=1", attachment["attachmentId"].as_str().unwrap());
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
            }).to_string(),
        );
        assert!(response.starts_with(&format!("HTTP/1.1 {status} ")), "{response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    send("missing-source", json!([{"kind":"image","attachmentId":"missing-image"}]), 409);
    let input = json!([{
        "kind":"image","attachmentId":id,"sourceUrl":"file:///forged.png","imageDigest":"forged",
    }]);
    let admitted = send("owned-image", input.clone(), 200);
    let stored = &admitted["data"]["submittedTurn"]["projection"]["images"][0];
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
