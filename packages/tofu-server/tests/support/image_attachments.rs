//! Ordinary image-only composer admission through both real storage authorities.
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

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
