//! Authenticated editor patch against an existing owned PPTD deck.
use super::knowledge_batch_upload::json_response;
use super::slides_editor_html::{owner_credential, save_media, OWNER_KEY};
use super::slides_page_elements::materialize_deck;
use super::*;

const PATCH: &str = "/api/v4/slides/fixture-deck/pages/2/patch";
const ELEMENTS: &str = "/api/v4/slides/fixture-deck/pages/2/elements";

#[test]
fn native_slide_editor_patch_updates_owned_page_on_sqlite() {
    let root = scratch("slide-editor-patch-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("credential.create", owner_credential(), "slides-editor-key");
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    materialize_deck(&root);
    save_media(&root);
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_AUTH_MODE", "multi-user");
    });
    let before = json_response(
        &request_with_token(server.address, "GET", ELEMENTS, Some(OWNER_KEY)),
        200,
    );
    assert_eq!(before["data"]["elements"][0]["text"], "Quarterly report");
    let patch = json!({"ops":[{"op":"set_text","target":"heading","text":"Edited report"}]});
    let response = json_response(
        &request_with_body(
            server.address,
            "POST",
            PATCH,
            Some(OWNER_KEY),
            &patch.to_string(),
        ),
        200,
    );
    assert_eq!(response["data"]["ok"], true, "{response}");
    let after = json_response(
        &request_with_token(server.address, "GET", ELEMENTS, Some(OWNER_KEY)),
        200,
    );
    assert_eq!(after["data"]["elements"][0]["text"], "Edited report");
}
