//! Public reindex reads a verified original and atomically replaces its index.
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{read_connection_file, StorageV2Client};

const ORIGINAL: &str = "topic,answer\nrelease,red panda\n";
const DOCUMENT: &str = "stale-document";
const REINDEX: &str = "/api/v4/knowledge/documents/stale-document/reindex";
const CONTENT: &str = "/api/v4/knowledge/documents/stale-document/content";

#[test]
fn reindexes_verified_knowledge_source_through_tofu_db() {
    let root = scratch("knowledge-reindex-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let config = json!({
        "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let client = storage_client(&root, &config);
    client
        .command(
            "knowledge.document.create",
            seed().as_object(),
            Some("old-knowledge-document"),
            None,
        )
        .unwrap();
    verify_reindex(root, config, client, &authority);
}

#[test]
fn reindexes_verified_knowledge_source_through_sqlite() {
    let root = scratch("knowledge-reindex-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let config = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    sidecar.seed(
        "knowledge.document.create",
        seed(),
        "old-knowledge-document",
    );
    let client = storage_client(&root, &config);
    verify_reindex(root, config, client, &sidecar.authority);
}

fn storage_client(root: &Path, config: &Value) -> Arc<StorageV2Client> {
    let path = root.join("fixture-storage.json");
    std::fs::write(&path, config.to_string()).unwrap();
    let client = Arc::new(StorageV2Client::new(read_connection_file(&path).unwrap()).unwrap());
    client.install_credential_redaction(&root.join("data"));
    client
}

fn seed() -> Value {
    json!({
        "user_id":1, "document_id":DOCUMENT,
        "document":{
            "id":DOCUMENT,"name":"release.csv","stored_name":"release.immutable",
            "sha256":format!("{:x}", Sha256::digest(ORIGINAL.as_bytes())),
            "kind":"csv","size_bytes":ORIGINAL.len(),"method":"legacy",
            "warnings_json":"[]","text_chars":14,"chunk_count":1,"pages":0,"scope":"library",
            "media_metadata_json":"{}","created_at":10.0,"updated_at":11.0,"assets":[],
            "chunks":[{"ordinal":0,"section":"","location":"","content":"incorrect text","search_text":"incorrect text","assets":[]}],
        },
    })
}

fn verify_reindex(
    root: PathBuf,
    config: Value,
    client: Arc<StorageV2Client>,
    authority: &FakeAuthority,
) {
    let source_dir = root.join("data/knowledge-files/1/sources");
    std::fs::create_dir_all(&source_dir).unwrap();
    let source = source_dir.join("release.immutable");
    std::fs::write(&source, ORIGINAL).unwrap();
    let server = start_server_at_connection(root.clone(), config, |_, _| {});
    let call = |status: u16| {
        let response = request_with_body(server.address, "POST", REINDEX, None, "{}");
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let old = get(server.address, CONTENT);
    assert!(old.contains("incorrect text"), "{old}");
    let result = call(200);
    let metadata = &result["data"]["reindexed"];
    assert_eq!(metadata["id"], DOCUMENT);
    assert_eq!(metadata["name"], "release.csv");
    assert_eq!(metadata["scope"], "library");
    assert_eq!(metadata["method"], "delimited-table-local");
    assert!(result["data"]["documents"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == DOCUMENT)));
    assert!(metadata.get("chunks").is_none());
    assert_eq!(std::fs::read_to_string(&source).unwrap(), ORIGINAL);
    let current = get(server.address, CONTENT);
    assert!(
        current.contains("red panda") && !current.contains("incorrect text"),
        "{current}"
    );

    let replace = authority
        .seen
        .lock()
        .unwrap()
        .iter()
        .find(|(operation, _)| operation == "knowledge.document.replace")
        .unwrap()
        .1
        .clone();
    let stale = client
        .command(
            "knowledge.document.replace",
            replace.as_object(),
            Some("stale-reindex-revision"),
            None,
        )
        .unwrap_err();
    assert_eq!(stale.code, "database_conflict");

    std::fs::write(&source, ORIGINAL.replace("red panda", "bad panda")).unwrap();
    assert_eq!(call(409)["code"], "knowledge_source_changed");
    assert!(get(server.address, CONTENT).contains("red panda"));

    // Identical bytes via a symbolic link still cannot serve as the owned original.
    let external = root.join("outside-original");
    std::fs::write(&external, ORIGINAL).unwrap();
    std::fs::remove_file(&source).unwrap();
    std::os::unix::fs::symlink(&external, &source).unwrap();
    call(400);
    assert!(get(server.address, CONTENT).contains("red panda"));

    let response = request_with_body(
        server.address,
        "POST",
        "/api/v4/knowledge/documents/absent/reindex",
        None,
        "{}",
    );
    assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
}
