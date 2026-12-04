//! Owner-scoped HTTP serving of retained knowledge asset originals.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const ASSET: &str = "/api/v4/knowledge/assets/retained-image";
const MIME: &str = "image/x-portable-pixmap";
const ORIGINAL: &str = "P3\n1 1\n255\n0 64 255\n";
const NAME: &str = "retained-image.ppm";

#[test]
fn serves_knowledge_asset_original_through_sqlite() {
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
fn serves_knowledge_asset_original_through_tofu_db() {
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

fn verify_original(root: PathBuf, connection: Value, foreign_connection: Value) {
    let connection_file = root.join("asset-fixture-connection.json");
    std::fs::write(&connection_file, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&connection_file).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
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

    let get_response = get(server.address, ASSET);
    let (headers, body) = get_response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{get_response}");
    assert!(headers.contains(&format!("content-type: {MIME}")));
    assert!(headers.contains("cache-control: private, no-store"));
    assert!(headers.contains("x-content-type-options: nosniff"));
    assert_eq!(body, ORIGINAL);

    let head_response = request(server.address, "HEAD", ASSET);
    let (headers, body) = head_response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{head_response}");
    assert!(headers.contains(&format!("content-length: {}", ORIGINAL.len())));
    assert!(body.is_empty());

    let other = start_server_at_connection(
        scratch(&format!("{}-foreign-asset", server.address.port())),
        foreign_connection,
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let foreign_dir = other.data_dir.join("knowledge-files/2/assets");
    std::fs::create_dir_all(&foreign_dir).unwrap();
    std::fs::write(foreign_dir.join(NAME), ORIGINAL).unwrap();
    json_response(
        &request_with_token(other.address, "GET", ASSET, Some(OTHER_KEY)),
        404,
    );

    let outside = root.join("outside-assets");
    std::fs::create_dir(&outside).unwrap();
    std::fs::rename(&asset, outside.join(NAME)).unwrap();
    std::os::unix::fs::symlink(outside.join(NAME), &asset).unwrap();
    json_response(&get(server.address, ASSET), 404);
    std::fs::remove_file(&asset).unwrap();
    std::fs::remove_dir(&assets).unwrap();
    std::os::unix::fs::symlink(&outside, &assets).unwrap();
    json_response(&get(server.address, ASSET), 404);
}
