//! Authenticated editor iframe HTML sourced from a persisted owned PPTD page.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::slides_page_elements::materialize_deck;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PAGE: &str = "/api/v4/slides/fixture-deck/pages/2.html";
pub(super) const OWNER_KEY: &str = "tofu_live_slides_editor_owner_fixture";

pub(super) fn owner_credential() -> Value {
    json!({
        "owner_user_id":1,"tenant_id":"","credential_id":"slides-editor-key",
        "name":"Slides editor fixture","prefix":"tofu_live_","scopes":["conversations"],
        "secret_hash":format!("{:x}",Sha256::digest(OWNER_KEY)),
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
    })
}

pub(super) fn save_media(root: &Path) -> String {
    let media = root.join("data/slides/jobs/fixture-deck/deck/media");
    std::fs::create_dir_all(&media).unwrap();
    let png = tofu_core_utils::vault_api_utils::qr_matrix_to_png_data_uri(&[vec![1]], 16, 0);
    let bytes = STANDARD
        .decode(png.strip_prefix("data:image/png;base64,").unwrap())
        .unwrap();
    std::fs::write(media.join("chart.png"), bytes).unwrap();
    png
}

#[test]
fn native_slide_editor_html_renders_owned_page_on_sqlite() {
    let root = scratch("slide-editor-html-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("credential.create", owner_credential(), "slides-editor-key");
    seed_other(|operation, payload, command| sidecar.seed(operation, payload, command));
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut other = connection.clone();
    other["ownerId"] = json!(2);
    verify_html(root, connection, other);
}

#[test]
fn native_slide_editor_html_renders_owned_page_on_tofudb() {
    let root = scratch("slide-editor-html-tofudb");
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
    verify_html(root, connection(owner.port, 1), connection(other.port, 2));
}

fn verify_html(root: PathBuf, owner: Value, other: Value) {
    materialize_deck(&root);
    let png = save_media(&root);
    let page = root.join("data/slides/jobs/fixture-deck/deck/pages/03.page");
    let source = std::fs::read_to_string(&page).unwrap();
    std::fs::write(
        &page,
        format!(
            r#"{source}
  - elementId: remote
    elementType: image
    bounds: [700, 200, 100, 80]
    src: https://example.invalid/offline-preview.png
background:
  type: image
  src: media/chart.png
"#
        ),
    )
    .unwrap();
    let server = start_server_at_connection(root.clone(), owner, |_, cmd| {
        cmd.env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(&get(server.address, PAGE), 401);
    let request = |method, path| request_with_token(server.address, method, path, Some(OWNER_KEY));
    let response = request("GET", PAGE);
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
    assert!(headers.contains("content-type: text/html; charset=utf-8"));
    assert!(headers.contains("cache-control: private, no-store"));
    let csp = headers
        .lines()
        .find(|header| header.starts_with("content-security-policy:"))
        .unwrap();
    for directive in [
        "default-src 'none'",
        "script-src 'none'",
        "img-src data:",
        "frame-ancestors 'self'",
        "sandbox allow-same-origin",
    ] {
        assert!(csp.contains(directive), "{csp}");
    }
    assert!(headers.contains("x-content-type-options: nosniff"));
    assert!(body.contains("data-element-id=\"heading\""));
    assert!(body.contains("data-element-id=\"asset\""));
    assert_eq!(body.matches(&png).count(), 2);
    assert!(!body.contains("https://example.invalid/offline-preview.png"));
    assert!(!body.contains("file://"));

    let first = request("GET", "/api/v4/slides/fixture-deck/pages/1.html");
    assert!(first.contains("data-element-id=\"outcome--value\""));
    assert!(!first.contains("data-element-id=\"heading\""));
    let head = request("HEAD", PAGE);
    let (head_headers, head_body) = head.split_once("\r\n\r\n").unwrap();
    assert!(head_headers.starts_with("HTTP/1.1 200 "));
    assert!(head_headers.contains(&format!("content-length: {}", body.len())));
    assert!(head_headers.contains(csp));
    assert!(head_body.is_empty());
    json_response(
        &request("GET", "/api/v4/slides/fixture-deck/pages/3.html"),
        404,
    );

    let updated = source.replace("Quarterly", "Updated");
    std::fs::write(page, updated).unwrap();
    assert!(request("GET", PAGE).contains("Updated"));
    drop(server);
    let foreign = start_server_at_connection(root, other, |_, cmd| {
        cmd.env("TOFUDB_OWNER_ID", "2")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(
        &request_with_token(foreign.address, "GET", PAGE, Some(OTHER_KEY)),
        404,
    );
}
