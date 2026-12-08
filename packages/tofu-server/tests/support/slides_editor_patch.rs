//! Authenticated editor patch against an existing owned PPTD deck.
use super::artifact_owner_reads::managed_browser_fixture;
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::slides_editor_html::{owner_credential, save_media, OWNER_KEY};
use super::slides_page_elements::materialize_deck;
use super::*;
use tofu_media_studio::slides::ooxml::{parse_zip_directory, read_zip_entry};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PATCH: &str = "/api/v4/slides/fixture-deck/pages/2/patch";
const ELEMENTS: &str = "/api/v4/slides/fixture-deck/pages/2/elements";
const PREVIEW: &str = "/api/v4/slides/fixture-deck/pages/2.png";
const DOWNLOAD: &str = "/api/v4/slides/fixture-deck/file";

#[test]
#[ignore = "requires managed Chromium and Linux atomic directory exchange"]
fn native_slide_editor_patch_updates_owned_page_on_sqlite() {
    let root = scratch("slide-editor-patch-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("credential.create", owner_credential(), "slides-editor-key");
    seed_other(|operation, payload, command| sidecar.seed(operation, payload, command));
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut other = connection.clone();
    other["ownerId"] = json!(2);
    verify_patch(root, connection, other);
}

#[test]
#[ignore = "requires managed Chromium and Linux atomic directory exchange"]
fn native_slide_editor_patch_updates_owned_page_on_tofudb() {
    let root = scratch("slide-editor-patch-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_owner(Some(database.clone()), 1);
    let other = authority_with_owner(Some(database), 2);
    let client_for = |port, id| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            port,
            TOKEN.as_bytes(),
            id,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    };
    client_for(owner.port, 1)
        .command(
            "credential.create",
            owner_credential().as_object(),
            Some("slides-editor-key"),
            None,
        )
        .unwrap();
    let client = client_for(other.port, 2);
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
    verify_patch(root, connection(owner.port, 1), connection(other.port, 2));
}

fn verify_patch(root: PathBuf, owner: Value, other: Value) {
    materialize_deck(&root);
    save_media(&root);
    let deck = root.join("data/slides/jobs/fixture-deck/deck");
    let manifest = deck.join("deck.pptd");
    let manifest_text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, format!("{manifest_text}\ntheme:\n  textStyles:\n    bignum: {{fontSize: 48}}\n    body: {{fontSize: 24}}\n")).unwrap();
    let source_page = deck.join("pages/03.page");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&deck, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&source_page, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let original = std::fs::read(&source_page).unwrap();
    let browser = tofu_browser::pdf_print::managed_chromium(Path::new("."))
        .expect("install managed Chromium before running slide editor certification");
    let browser_cache = managed_browser_fixture(&root, Some(&browser));
    let server = start_server_at_connection(root.clone(), owner, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("PLAYWRIGHT_BROWSERS_PATH", browser_cache);
    });
    let before = json_response(
        &request_with_token(server.address, "GET", ELEMENTS, Some(OWNER_KEY)),
        200,
    );
    assert_eq!(before["data"]["elements"][0]["text"], "Quarterly report");
    let patch = json!({"ops":[{"op":"set_text","target":"heading","text":"Edited report"}]});
    let style = json!({"ops":[{"op":"set_style","target":"heading","props":{"fontSize":37}}]});
    let address = server.address;
    let first = thread::spawn(move || post_patch(address, &patch, OWNER_KEY));
    let second = post_patch(address, &style, OWNER_KEY);
    for receipt in [first.join().unwrap(), second] {
        let response = json_response(&receipt, 200);
        assert_eq!(response["data"]["ok"], true, "{response}");
        assert_eq!(response["data"]["preview_url"], PREVIEW);
        assert_eq!(response["data"]["download"], DOWNLOAD);
        assert_eq!(response["data"]["layout_checked"], false);
    }
    let after = json_response(
        &request_with_token(server.address, "GET", ELEMENTS, Some(OWNER_KEY)),
        200,
    );
    assert_eq!(after["data"]["elements"][0]["text"], "Edited report");
    assert_eq!(after["data"]["elements"][0]["style"]["fontSize"], 37);
    let html = request_with_token(
        server.address,
        "GET",
        "/api/v4/slides/fixture-deck/pages/2.html",
        Some(OWNER_KEY),
    );
    assert!(html.starts_with("HTTP/1.1 200 ") && html.contains("Edited report"));
    let preview = download(server.address, PREVIEW);
    assert_eq!(&preview[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(
        u32::from_be_bytes(preview[16..20].try_into().unwrap()),
        1840
    );
    assert_eq!(
        u32::from_be_bytes(preview[20..24].try_into().unwrap()),
        1040
    );
    let pptx = download(server.address, DOWNLOAD);
    let entries = parse_zip_directory(&pptx).unwrap();
    let part = entries
        .iter()
        .find(|part| part.name == "ppt/slides/slide2.xml")
        .unwrap();
    let xml = read_zip_entry(&pptx, part, 8 * 1024 * 1024).unwrap();
    assert!(std::str::from_utf8(&xml).unwrap().contains("Edited report"));
    let versions = deck.join(".versions");
    assert_eq!(
        std::fs::read(versions.join("1/pages/03.page")).unwrap(),
        original
    );
    let index = versions.join("versions.json");
    let timeline = std::fs::read(&index).unwrap();
    let snapshots: Value = serde_json::from_slice(&timeline).unwrap();
    assert_eq!(snapshots.as_array().unwrap().len(), 2);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&deck).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&source_page)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
    }

    std::fs::write(deck.join("media/invalid.png"), b"not a PNG").unwrap();
    let persisted = std::fs::read(&source_page).unwrap();
    let bad = json!({"ops":[{"op":"swap_image","target":"asset","src":"media/invalid.png"}]});
    let failed = json_response(&post_patch(server.address, &bad, OWNER_KEY), 200);
    assert_eq!(failed["data"]["ok"], false, "{failed}");
    assert_eq!(std::fs::read(source_page).unwrap(), persisted);
    assert_eq!(std::fs::read(index).unwrap(), timeline);
    assert_eq!(download(server.address, PREVIEW), preview);
    assert_eq!(download(server.address, DOWNLOAD), pptx);
    drop(server);

    let foreign = start_server_at_connection(root, other, |_, command| {
        command
            .env("TOFUDB_OWNER_ID", "2")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(&post_patch(foreign.address, &bad, OTHER_KEY), 404);
}

fn post_patch(address: SocketAddr, operations: &Value, key: &str) -> String {
    let response = request_with_body_bytes_timeout(
        address,
        "POST",
        PATCH,
        Some(key),
        &operations.to_string(),
        tofu_browser::pdf_print::PRINT_TIMEOUT * 2 + HTTP_RESPONSE_TIMEOUT,
    );
    String::from_utf8(response).unwrap()
}

fn download(address: SocketAddr, path: &str) -> Vec<u8> {
    let response = request_with_body_bytes(address, "GET", path, Some(OWNER_KEY), "");
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    assert!(response[..split].starts_with(b"HTTP/1.1 200 "));
    response[split + 4..].to_vec()
}
