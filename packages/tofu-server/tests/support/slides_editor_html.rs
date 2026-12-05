//! Authenticated editor iframe HTML sourced from a persisted owned PPTD page.
use super::knowledge_batch_upload::json_response;
use super::slides_page_elements::materialize_deck;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};

const PAGE: &str = "/api/v4/slides/fixture-deck/pages/2.html";
const OWNER_KEY: &str = "tofu_live_slides_editor_owner_fixture";

fn owner_credential() -> Value {
    json!({
        "owner_user_id":1,"tenant_id":"","credential_id":"slides-editor-key",
        "name":"Slides editor fixture","prefix":"tofu_live_","scopes":["conversations"],
        "secret_hash":format!("{:x}",Sha256::digest(OWNER_KEY)),
        "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
    })
}

fn save_media(root: &Path) -> String {
    let media = root.join("data/slides/jobs/fixture-deck/deck/media");
    std::fs::create_dir_all(&media).unwrap();
    let png = tofu_core_lib::vault_api_utils::qr_matrix_to_png_data_uri(&[vec![1]], 16, 0);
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
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    materialize_deck(&root);
    let png = save_media(&root);
    let server = start_server_at_connection(root, connection, |_, cmd| {
        cmd.env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(&get(server.address, PAGE), 401);
    let response = request_with_token(server.address, "GET", PAGE, Some(OWNER_KEY));
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(body.contains("data-element-id=\"heading\""));
    assert!(body.contains(&png));
}
