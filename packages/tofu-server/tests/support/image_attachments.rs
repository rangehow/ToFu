//! Ordinary image-only composer admission through both real storage authorities.
use super::*;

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
            "base64":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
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
