//! The authenticated UI language mirror is durable on either selected authority.

use super::*;

const PATH: &str = "/api/v4/users/me/ui-language";

#[test]
fn ui_language_mirror_round_trips_on_tofu_db() {
    let root = scratch("ui-language-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    verify_language(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
    );
}

#[test]
fn ui_language_mirror_round_trips_on_sqlite() {
    let root = scratch("ui-language-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify_language(&root, connection.clone());
    let config = root.join("scope-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let client = tofu_storage_client::StorageV2Client::new(
        tofu_storage_client::read_connection_file(&config).unwrap(),
    )
    .unwrap();
    client.set_write_redactor(Arc::new(
        tofu_storage_client::KnownCredentialRedactor::default(),
    ));
    let foreign_key = json!({"namespace":"ui.language.mirror.v1","user_id":1,"key":"2"});
    assert_eq!(
        client
            .query("record.get", foreign_key.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    for value in [
        json!({"owner":2,"language":"en"}),
        json!({"owner":1,"language":"unknown"}),
    ] {
        let invalid = json!({
            "namespace":"ui.language.mirror.v1","user_id":1,"key":"1",
            "expected_version":2,"value":value,
        });
        let error = client
            .command(
                "record.put",
                invalid.as_object(),
                Some("invalid-ui-mirror"),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
}

fn verify_language(root: &Path, connection: Value) {
    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let read = |server: &RunningServer| {
        knowledge_batch_upload::json_response(&get(server.address, PATH), 200)["data"].clone()
    };
    let change = |method, payload: Value, status| {
        let response = request_with_body(server.address, method, PATH, None, &payload.to_string());
        knowledge_batch_upload::json_response(&response, status)
    };
    assert_eq!(
        read(&server),
        json!({"language":null,"ownerId":1,"revision":0})
    );
    change("POST", json!({"expectedOwnerId":2,"language":"en"}), 403);
    change(
        "POST",
        json!({"expectedOwnerId":1,"language":"unknown"}),
        400,
    );
    let created = change("POST", json!({"expectedOwnerId":1,"language":"en"}), 200);
    assert_eq!(
        created["data"],
        json!({"language":"en","ownerId":1,"revision":1})
    );
    let retry = change("POST", json!({"expectedOwnerId":1,"language":"ja"}), 200);
    assert_eq!(retry["data"], created["data"]);
    change(
        "PUT",
        json!({"expectedOwnerId":1,"language":"zh","expectedRevision":0}),
        409,
    );
    let updated = change(
        "PUT",
        json!({"expectedOwnerId":1,"language":"zh","expectedRevision":1}),
        200,
    );
    assert_eq!(
        updated["data"],
        json!({"language":"zh","ownerId":1,"revision":2})
    );
    drop(server);

    let restarted = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    assert_eq!(read(&restarted), updated["data"]);
}
