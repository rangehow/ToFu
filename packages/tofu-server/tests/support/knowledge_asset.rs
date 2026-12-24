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
        client
            .command(operation, payload.as_object(), Some(command), None)
            .unwrap()
    });
}

fn verify_visual_optout(
    root: PathBuf,
    connection: Value,
    storage_command: impl Fn(&StorageV2Client, &str, Value, &str) -> Value,
) {
    let client = fixture_storage(&root.join("owner-storage.json"), &connection);
    let consent = storage_command(
        &client,
        "knowledge.settings.patch",
        json!({"user_id":1,"enabled":true,"visual_enrichment":true}),
        "saved-visual-consent",
    );
    assert_eq!(consent["visual_enrichment"], true);
    seed_activity_document(
        &client,
        1,
        "visual-activity",
        "library",
        &["pending", "running", "failed"],
    );

    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let before = json_response(&get(server.address, ACTIVITY), 200);
    assert_eq!(
        before["data"],
        json!({"pending_assets":2,"asset_issues":1,"visual_enrichment":true})
    );

    for _ in 0..2 {
        let response = request_with_body(
            server.address,
            "POST",
            SETTINGS,
            None,
            r#"{"visual_enrichment":false}"#,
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
    let claim = storage_command(
        &client,
        "knowledge.asset.claim",
        json!({"user_id":1}),
        "claim-after-visual-consent-revoked",
    );
    assert!(claim.is_null(), "{claim}");

    let reopened = start_server_at_connection(root, connection, |_, _| {});
    let activity = json_response(&get(reopened.address, ACTIVITY), 200);
    assert_eq!(
        activity["data"],
        json!({"pending_assets":1,"asset_issues":1,"visual_enrichment":false})
    );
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

#[test]
fn serves_native_visual_enrichment_through_sqlite() {
    let root = scratch("knowledge-vision-worker-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify_native_visual_worker(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
}

#[test]
fn serves_native_visual_enrichment_through_tofu_db() {
    let root = scratch("knowledge-vision-worker-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    verify_native_visual_worker(
        root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
    );
}

fn verify_native_visual_worker(root: PathBuf, connection: Value) {
    use base64::{engine::general_purpose::STANDARD, Engine};
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aQcwAAAAASUVORK5CYII=";
    const DESCRIPTION: &str = "A single blue square from the local vision fixture.";
    let client = fixture_storage(&root.join("vision-storage.json"), &connection);
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", port.local_addr().unwrap());
    let model = json!({"creator_id":"local","model_id":"fixture-vision"});
    let routing = json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"fixture-vision","display_name":"Vision","capabilities":["vision"],"context_window":16384}],
        "providers":[{"provider_id":"ollama","name":"Ollama","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"local","provider_id":"ollama","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"local","provider_access_id":"local","base_url":base_url,"protocol":"local_serve","priority":1,"enabled":true}],
        "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity",
            "enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[model]},"quota_policy":{}}],
        "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed",
            "model":model,"capabilities":["vision"],"context_window":16384,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}}],
        "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local","wire_model_id":"fixture-vision-wire",
            "priority":1,"max_output_tokens":256,"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[]
    });
    client.command("model_routing.commit", json!({
        "owner_user_id":1,"tenant_id":"","expected_revision":0,"document":routing,"updated_at":11.0,
    }).as_object(), Some("vision-test-catalog"), None).unwrap();

    let image = STANDARD.decode(PNG).unwrap();
    let sha = format!("{:x}", Sha256::digest(&image));
    let assets = root.join("data/knowledge-files/1/assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("local-vision.png"), &image).unwrap();
    let document = json!({
        "user_id":1,"document_id":"vision-document","document":{
            "id":"vision-document","name":"Vision document","kind":"image","stored_name":"vision-original.png",
            "sha256":sha,"size_bytes":image.len(),"method":"fixture","text_chars":6,"chunk_count":1,"scope":"library",
            "created_at":100,"updated_at":100,
            "chunks":[{"ordinal":0,"content":"image","search_text":"image","assets":[{"id":"local-vision","relation":"primary"}]}],
            "assets":[{"id":"local-vision","ordinal":0,"kind":"image","mime_type":"image/png",
                "stored_name":"local-vision.png","size_bytes":image.len(),"sha256":sha,"page":1,
                "enrichment_status":"pending","created_at":100,"updated_at":100}],
        }
    });
    client
        .command(
            "knowledge.document.create",
            document.as_object(),
            Some("vision-document-fixture"),
            None,
        )
        .unwrap();
    std::fs::create_dir_all(root.join("data/config")).unwrap();
    std::fs::write(root.join("data/config/server_config.json"), "{}").unwrap();
    let server = start_server_at_connection(root, connection, |_, _| {});
    port.set_nonblocking(true).unwrap();
    assert!(matches!(port.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
    let provider = thread::spawn(move || {
        let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
        let mut reader = loop {
            match port.accept() {
                Ok((socket, _)) => {
                    socket
                        .set_read_timeout(Some(FIXTURE_STARTUP_TIMEOUT))
                        .unwrap();
                    break BufReader::new(socket);
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(15));
                }
                Err(error) => panic!("No native vision request: {error}"),
            }
        };
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((field, value)) = line.split_once(':') {
                if field.eq_ignore_ascii_case("content-length") {
                    size = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; size];
        reader.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], "fixture-vision-wire");
        assert!(
            request["messages"][0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| { part["image_url"]["url"] == format!("data:image/png;base64,{PNG}") }),
            "{request}"
        );
        let delta = json!({"choices":[{"index":0,"delta":{"content":DESCRIPTION},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":16,"completion_tokens":12,"total_tokens":28}});
        let body = format!("data: {delta}\n\ndata: [DONE]\n\n");
        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        port
    });

    let enabled = json_response(
        &request_with_body(
            server.address,
            "POST",
            SETTINGS,
            None,
            r#"{"visual_enrichment":true}"#,
        ),
        200,
    );
    assert_eq!(enabled["data"]["visual_enrichment"], true);
    let asset = json!({"user_id":1,"asset_id":"local-vision"});
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    let ready = loop {
        let row = client
            .query("knowledge.asset.get", asset.as_object(), None, None)
            .unwrap();
        if row["enrichment_status"] == "ready" {
            break row;
        }
        assert_ne!(row["enrichment_status"], "failed", "{row}");
        assert!(
            Instant::now() < deadline,
            "Awaiting the native vision worker: {row}"
        );
        thread::sleep(Duration::from_millis(30));
    };
    assert_eq!(ready["description"], DESCRIPTION);
    let index = json!({"user_id":1,"document_id":"vision-document","tokens":["blue"],"limit":4});
    let candidates = client
        .query("knowledge.search.candidates", index.as_object(), None, None)
        .unwrap();
    assert!(
        candidates.to_string().contains("vision-document"),
        "{candidates}"
    );
    let mut stale = asset;
    stale["expected_claim_updated_at"] = ready["updated_at"].clone();
    stale["updates"] = json!({"description":"stale overwrite","enrichment_status":"ready"});
    let conflict = client
        .command(
            "knowledge.asset.update",
            stale.as_object(),
            Some("stale-vision-holder"),
            None,
        )
        .unwrap_err();
    assert_eq!(conflict.code, "database_conflict");
    let port = provider.join().unwrap();
    assert!(matches!(port.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
}
