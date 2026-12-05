//! Valid browser-shaped multipart PPTX import through the configured Rust host.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_media_studio::slides::{
    export_pptx::write_pptx_package,
    ooxml::{parse_zip_directory, read_zip_entry, ZipWriter},
};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const IMPORT: &str = "/api/v4/slides/import-template";

fn branded_pptx(root: &Path) -> Vec<u8> {
    let path = root.join("brand.pptx");
    write_pptx_package(&json!({
        "out_path":path,
        "deck":{"width":960,"height":540,"pages":[{"elements":[
            {"elementId":"body","elementType":"text","bounds":[90,90,600,100],
             "content":{"text":"Brand example"}}
        ]}]},
    }))
    .unwrap();
    let source = std::fs::read(path).unwrap();
    let mut output = ZipWriter::new();
    for part in parse_zip_directory(&source).unwrap() {
        let bytes = read_zip_entry(&source, &part, 8 * 1024 * 1024).unwrap();
        if part.name == "ppt/theme/theme1.xml" {
            let theme = std::str::from_utf8(&bytes).unwrap();
            assert!(theme.contains("4F81BD"));
            let modified = theme
                .replace("4F81BD", "13579B")
                .replace(
                    "<a:majorFont><a:latin typeface=\"MiSans\"/><a:ea typeface=\"MiSans\"/>",
                    "<a:majorFont><a:latin typeface=\"Brand Serif\"/><a:ea typeface=\"Brand Serif\"/>",
                )
                .replace(
                    "<a:minorFont><a:latin typeface=\"MiSans\"/><a:ea typeface=\"MiSans\"/>",
                    "<a:minorFont><a:latin typeface=\"Brand Text\"/><a:ea typeface=\"Brand Text\"/>",
                );
            output.add_file(&part.name, modified.as_bytes()).unwrap();
        } else {
            output.add_file(&part.name, &bytes).unwrap();
        }
    }
    output.finish().unwrap()
}

fn upload(address: SocketAddr, bytes: &[u8], title: &str, key: Option<&str>) -> String {
    let mut body = format!(
        "--slide-template-fixture\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n\
         --slide-template-fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"brand.pptx\"\r\n\r\n"
    ).into_bytes();
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--slide-template-fixture--\r\n");
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    write!(stream,
        "POST {IMPORT} HTTP/1.1\r\nHost: test\r\n{auth}Content-Type: multipart/form-data; boundary=slide-template-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    ).unwrap();
    stream.write_all(&body).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn native_slide_template_import_persists_normalized_theme_on_sqlite() {
    let root = scratch("slide-template-sqlite");
    let authority = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|operation, payload, command| authority.seed(operation, payload, command));
    let connection = json!({
        "host":"127.0.0.1","port":authority.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut other = connection.clone();
    other["ownerId"] = json!(2);
    verify_template_store(root, connection, other);
}

#[test]
fn native_slide_template_import_persists_normalized_theme_on_tofudb() {
    let root = scratch("slide-template-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_owner(Some(database.clone()), 1);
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
    seed_other(|operation, payload, command| {
        client
            .command(operation, payload.as_object(), Some(command), None)
            .unwrap()
    });
    let connection = |port, id| {
        json!({
            "host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":id,"tenantId":1,
        })
    };
    verify_template_store(root, connection(owner.port, 1), connection(other.port, 2));
}

fn verify_template_store(root: PathBuf, owner: Value, other: Value) {
    let source = branded_pptx(&root);
    let store = root.join("data/slides/templates");
    let server = start_server_at_connection(root.clone(), owner, |_, _| {});
    let send = |address, title, key| {
        json_response(&upload(address, &source, title, key), 200)["data"].clone()
    };
    let result = send(server.address, "Fixture Brand", None);
    assert_eq!(result["title"], "Fixture Brand");
    assert_eq!(result["theme"]["colors"]["primary"], "#13579B");
    assert_eq!(result["size"], json!([960, 540]));
    assert_eq!(result["source_pages"], 1);
    assert_eq!(
        result["theme"]["textStyles"]["body"]["fontFamily"],
        "MiSans"
    );
    assert_eq!(
        result["theme"]["textStyles"]["title"]["fontFamily"],
        "Noto Serif SC"
    );
    assert_eq!(result["font_substitutions"]["Brand Text"], "MiSans");
    assert_eq!(result["font_substitutions"]["Brand Serif"], "Noto Serif SC");
    assert!(result.get("owner_user_id").is_none());
    let id = result["template_id"].as_str().unwrap();
    assert!(id.starts_with("tpl_"));
    let owner_record = store.join(id).join("template.json");
    assert_eq!(
        std::fs::read(store.join(id).join("source.pptx")).unwrap(),
        source
    );
    let snapshot = std::fs::read(&owner_record).unwrap();
    let record: Value = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(record["owner_user_id"], 1);
    assert_eq!(record["theme"], result["theme"]);
    assert_eq!(record["font_substitutions"], result["font_substitutions"]);

    let mut invalid = ZipWriter::new();
    invalid
        .add_file("readme.txt", b"not a presentation")
        .unwrap();
    let failed = upload(server.address, &invalid.finish().unwrap(), "Invalid", None);
    json_response(&failed, 400);
    assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
    drop(server);

    let restarted = start_server_at_connection(root, other, |_, cmd| {
        cmd.env("TOFUDB_OWNER_ID", "2")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(
        &upload(restarted.address, &source, "Fixture Brand", None),
        401,
    );
    let second = send(restarted.address, "Fixture Brand", Some(OTHER_KEY));
    assert_ne!(second["template_id"], id);
    let second_record = store
        .join(second["template_id"].as_str().unwrap())
        .join("template.json");
    let record: Value = serde_json::from_slice(&std::fs::read(second_record).unwrap()).unwrap();
    assert_eq!(record["owner_user_id"], 2);
    assert_eq!(record["theme"], result["theme"]);
    assert_eq!(std::fs::read(&owner_record).unwrap(), snapshot);
    assert_eq!(std::fs::read_dir(&store).unwrap().count(), 2);
}
