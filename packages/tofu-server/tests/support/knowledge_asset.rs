//! Owner-scoped HTTP serving of retained knowledge assets and activity.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const ACTIVITY: &str = "/api/v4/knowledge/activity";
const SETTINGS: &str = "/api/v4/knowledge/settings";
const ASSET: &str = "/api/v4/knowledge/assets/retained-image";
const THUMBNAIL: &str = "/api/v4/knowledge/assets/retained-image?thumbnail=1";
const MIME: &str = "image/x-portable-pixmap";
const ORIGINAL: &str = "P3\n1 1\n255\n0 64 255\n";
const NAME: &str = "retained-image.ppm";

#[test]
fn serves_knowledge_asset_and_activity_through_sqlite() {
    let root = scratch("knowledge-asset-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|operation, payload, id| sidecar.seed(operation, payload, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    verify_original(root, owner, foreign);
}

#[test]
fn serves_knowledge_asset_and_activity_through_tofu_db() {
    let root = scratch("knowledge-asset-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other = authority_with_owner(Some(database), 2);
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        other.port,
        TOKEN.as_bytes(),
        2,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_other(|operation, payload, id| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    });
    verify_original(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        json!({"host":"127.0.0.1","port":other.port,"token":TOKEN,"ownerId":2,"tenantId":1}),
    );
}

#[test]
fn disables_knowledge_visual_enrichment_through_sqlite() {
    let root = scratch("knowledge-visual-optout-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify_visual_optout(root, connection, |_, operation, payload, command| {
        sidecar.seed(operation, payload, command)
    });
}

#[test]
fn disables_knowledge_visual_enrichment_through_tofu_db() {
    let root = scratch("knowledge-visual-optout-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection = json!({
        "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    verify_visual_optout(root, connection, |client, operation, payload, command| {
        client.command(
            operation,
            payload.as_object(),
            Some(command),
            None,
        ).unwrap()
    });
}

fn verify_visual_optout(
    root: PathBuf,
    connection: Value,
    storage_command: impl Fn(&StorageV2Client, &str, Value, &str) -> Value,
) {
    let client = fixture_storage(&root.join("owner-storage.json"), &connection);
    let consent = storage_command(&client, "knowledge.settings.patch",
        json!({"user_id":1,"enabled":true,"visual_enrichment":true}), "saved-visual-consent");
    assert_eq!(consent["visual_enrichment"], true);
    seed_activity_document(&client, 1, "visual-activity", "library", &["pending", "running", "failed"]);

    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let before = json_response(&get(server.address, ACTIVITY), 200);
    assert_eq!(before["data"], json!({"pending_assets":2,"asset_issues":1,"visual_enrichment":true}));

    for _ in 0..2 {
        let response = request_with_body(
            server.address, "POST", SETTINGS, None, r#"{"visual_enrichment":false}"#,
        );
        let saved = json_response(&response, 200);
        assert_eq!(saved["data"]["enabled"], true);
        assert_eq!(saved["data"]["available"], true);
        assert_eq!(saved["data"]["visual_enrichment"], false);
    }
    drop(server);

    // A worker may already have read the owner from the queue before opt-out.
    // Its next storage transaction must refuse even a previously running row
    // old enough for recovery. The opt-out route preserves that row for review.
    let claim = storage_command(&client, "knowledge.asset.claim", json!({"user_id":1}),
        "claim-after-visual-consent-revoked");
    assert!(claim.is_null(), "{claim}");

    let reopened = start_server_at_connection(root, connection, |_, _| {});
    let activity = json_response(&get(reopened.address, ACTIVITY), 200);
    assert_eq!(activity["data"], json!({"pending_assets":1,"asset_issues":1,"visual_enrichment":false}));
    let state = json_response(&get(reopened.address, "/api/v4/knowledge"), 200);
    assert_eq!(state["data"]["enabled"], true);
    assert_eq!(state["data"]["visual_enrichment"], false);
}

fn verify_original(root: PathBuf, connection: Value, foreign_connection: Value) {
    let client = fixture_storage(&root.join("owner-storage.json"), &connection);
    let document_id = "asset-document";
    let receipt = client.command(
        "knowledge.document.create",
        json!({
            "user_id":1,"document_id":document_id,"document":{
                "id":document_id,"sha256":format!("{:x}",Sha256::digest("fixture image document")),
                "name":"image.ppm","stored_name":"asset-document.source","kind":"image",
                "size_bytes":ORIGINAL.len(),"method":"fixture","text_chars":0,"chunk_count":0,
                "pages":1,"scope":"library","created_at":100,"updated_at":100,
                "chunks":[],"assets":[{
                    "id":"retained-image","kind":"image","ordinal":0,"mime_type":MIME,"stored_name":NAME,
                    "sha256":format!("{:x}",Sha256::digest(ORIGINAL)),"size_bytes":ORIGINAL.len(),
                    "width":1,"height":1,"page":1,"created_at":100,"updated_at":100,
                    "enrichment_status":"pending",
                }]
            }
        }).as_object(), Some("seed-asset-original"), None,
    ).unwrap();
    assert_eq!(receipt["document"]["id"], document_id);

    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    let assets = server.data_dir.join("knowledge-files/1/assets");
    std::fs::create_dir_all(&assets).unwrap();
    let asset = assets.join(NAME);
    std::fs::write(&asset, ORIGINAL).unwrap();

    for url in [ASSET, THUMBNAIL] {
        let get_response = get(server.address, url);
        let (headers, body) = get_response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{get_response}");
        assert!(headers.contains(&format!("content-type: {MIME}")));
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        assert_eq!(body, ORIGINAL);

        let head_response = request(server.address, "HEAD", url);
        let (headers, body) = head_response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{head_response}");
        assert!(headers.contains(&format!("content-length: {}", ORIGINAL.len())));
        assert!(body.is_empty());
    }

    let other = start_server_at_connection(
        scratch(&format!("{}-foreign-asset", server.address.port())),
        foreign_connection.clone(),
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let foreign_dir = other.data_dir.join("knowledge-files/2/assets");
    std::fs::create_dir_all(&foreign_dir).unwrap();
    std::fs::write(foreign_dir.join(NAME), ORIGINAL).unwrap();
    for url in [ASSET, THUMBNAIL] {
        json_response(
            &request_with_token(other.address, "GET", url, Some(OTHER_KEY)),
            404,
        );
    }

    seed_activity_document(&client, 1, "asset-shared", "shared", &["running", "failed"]);
    seed_activity_document(&client, 1, "asset-draft", "draft", &["pending", "failed"]);
    seed_activity_document(
        &client,
        1,
        "asset-attachment",
        "attachment",
        &["running", "no_vision"],
    );

    let foreign_activity = || request_with_token(other.address, "GET", ACTIVITY, Some(OTHER_KEY));
    let assert_activity = |response: String, pending_assets, asset_issues| {
        let result = json_response(&response, 200);
        assert_eq!(
            result["data"],
            json!({
                "pending_assets":pending_assets,"asset_issues":asset_issues,"visual_enrichment":false,
            })
        );
    };
    assert_activity(get(server.address, ACTIVITY), 2, 1);
    assert_activity(foreign_activity(), 0, 0);

    let foreign_storage = fixture_storage(&root.join("foreign-storage.json"), &foreign_connection);
    seed_activity_document(
        &foreign_storage,
        2,
        "foreign-asset-library",
        "library",
        &["pending", "failed", "no_vision"],
    );
    assert_activity(foreign_activity(), 1, 2);
    assert_activity(get(server.address, ACTIVITY), 2, 1);

    json_response(
        &request(
            server.address,
            "DELETE",
            "/api/v4/knowledge/documents/asset-shared",
        ),
        200,
    );
    assert_activity(get(server.address, ACTIVITY), 1, 0);

    let set_enabled = |address, token, enabled| {
        let response = request_with_body(
            address,
            "POST",
            "/api/v4/knowledge/settings",
            token,
            &json!({"enabled":enabled}).to_string(),
        );
        let state = json_response(&response, 200);
        assert_eq!(state["data"]["enabled"], enabled);
        assert_eq!(state["data"]["available"], enabled);
        assert_eq!(state["data"]["visual_enrichment"], false);
        assert!(!state["data"]["documents"].as_array().unwrap().is_empty());
    };
    let assert_state = |address, token, enabled| {
        let response = request_with_token(address, "GET", "/api/v4/knowledge", token);
        let state = json_response(&response, 200);
        assert_eq!(state["data"]["enabled"], enabled);
        assert_eq!(state["data"]["available"], enabled);
    };

    set_enabled(server.address, None, false);
    assert_state(server.address, None, false);
    assert_state(other.address, Some(OTHER_KEY), true);
    assert_activity(get(server.address, ACTIVITY), 1, 0);
    set_enabled(other.address, Some(OTHER_KEY), false);
    set_enabled(server.address, None, true);
    assert_state(server.address, None, true);
    assert_state(other.address, Some(OTHER_KEY), false);
    assert_activity(foreign_activity(), 1, 2);

    let outside = root.join("outside-assets");
    std::fs::create_dir(&outside).unwrap();
    std::fs::rename(&asset, outside.join(NAME)).unwrap();
    std::os::unix::fs::symlink(outside.join(NAME), &asset).unwrap();
    for url in [ASSET, THUMBNAIL] {
        json_response(&get(server.address, url), 404);
    }
    std::fs::remove_file(&asset).unwrap();
    std::fs::remove_dir(&assets).unwrap();
    std::os::unix::fs::symlink(&outside, &assets).unwrap();
    for url in [ASSET, THUMBNAIL] {
        json_response(&get(server.address, url), 404);
    }
}

fn fixture_storage(path: &Path, connection: &Value) -> StorageV2Client {
    std::fs::write(path, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(path).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
}

fn seed_activity_document(
    client: &StorageV2Client,
    owner: u64,
    id: &str,
    scope: &str,
    statuses: &[&str],
) {
    let assets = statuses
        .iter()
        .enumerate()
        .map(|(i, status)| {
            let asset_id = format!("{id}-{i}");
            json!({
                "id":asset_id,"ordinal":i,"kind":"image","mime_type":MIME,
                "stored_name":format!("{asset_id}.ppm"),"size_bytes":ORIGINAL.len(),
                "sha256":format!("{:x}",Sha256::digest(ORIGINAL)),
                "enrichment_status":status,"created_at":100,"updated_at":100,
            })
        })
        .collect::<Vec<_>>();
    let result = client.command(
        "knowledge.document.create",
        json!({
            "user_id":owner,"document_id":id,"document":{
                "id":id,"name":"fixture.ppm","kind":"image","stored_name":format!("{id}.source"),
                "sha256":format!("{:x}",Sha256::digest(id)),"size_bytes":ORIGINAL.len(),
                "method":"fixture","text_chars":0,"chunk_count":0,"scope":scope,
                "created_at":100,"updated_at":100,"chunks":[],"assets":assets,
            },
        }).as_object(), Some(id), None,
    ).unwrap();
    assert_eq!(result["document"]["id"], id);
}
