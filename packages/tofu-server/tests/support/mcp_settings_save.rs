//! Native MCP settings receipts and owner file integrity on both authorities.
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const SAVE: &str = "/api/v4/mcp/servers";
const OWNER_TOKEN: &str = "tofu_live_mcp_save_owner";
const OWNER_KEY: &str = "mcp-settings-save";

#[test]
fn sqlite_mcp_save_refuses_special_servers_without_modifying_owner_config() {
    let root = scratch("sqlite-mcp-server-save");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("credential.create", credential(""), OWNER_KEY);
    verify(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_mcp_save_refuses_special_servers_without_modifying_owner_config() {
    let root = scratch("tofudb-mcp-server-save");
    let daemon = start_native_authority_for_owner(&root, 1, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &daemon);
    client
        .command(
            "credential.create",
            credential("1").as_object(),
            Some(OWNER_KEY),
            None,
        )
        .unwrap();
    verify(root, connection);
}

fn credential(tenant: &str) -> Value {
    json!({
        "credential_id":OWNER_KEY,"owner_user_id":1,"tenant_id":tenant,
        "name":OWNER_KEY,"prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(OWNER_TOKEN)),
        "scopes":["chat"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
    })
}

fn verify(root: PathBuf, connection: Value) {
    let config_dir = root.join("data/config/mcp_servers");
    std::fs::create_dir_all(&config_dir).unwrap();
    let own = config_dir.join("1.json");
    let foreign = config_dir.join("2.json");
    let vendor = json!({
        "transport":"streamable-http","url":"https://overleaf.fixture.invalid/mcp","enabled":false,
    });
    let previous = json!({"vendor-alias":vendor});
    std::fs::write(&own, previous.to_string()).unwrap();
    std::fs::write(&foreign, br#"{"never-change-this-owner":{}}"#).unwrap();
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_DISABLE_EXECUTION_HOST", "1")
            .env_remove("TOFU_EXECUTION_HOST")
            .env_remove("TOFU_EXECUTION_CONTROL_URL");
    });
    let post = |payload: &Value, status| {
        json_response(
            &request_with_body(
                server.address,
                "POST",
                SAVE,
                Some(OWNER_TOKEN),
                &payload.to_string(),
            ),
            status,
        )
    };
    let regular = json!({
        "name":"fixture-plain","transport":"stdio","command":"unused-mcp-fixture","enabled":false,
    });
    json_response(
        &request_with_body(server.address, "POST", SAVE, None, &regular.to_string()),
        401,
    );
    let saved = post(&regular, 200);
    assert_eq!(
        saved["data"]["message"],
        "Server \"fixture-plain\" configured"
    );
    let committed = std::fs::read(&own).unwrap();
    let stored: Value = serde_json::from_slice(&committed).unwrap();
    assert_eq!(stored["fixture-plain"]["enabled"], false);
    assert_eq!(stored["fixture-plain"]["command"], "unused-mcp-fixture");
    assert_eq!(stored["vendor-alias"], vendor);

    for protected in [
        json!({"name":"Overleaf","transport":"stdio","command":"unused","enabled":false}),
        json!({"name":"learning","transport":"stdio","command":"xuecheng-mcp","enabled":false}),
        json!({"name":"vendor-alias","transport":"stdio","command":"unused","enabled":false}),
    ] {
        let reply = post(&protected, 409);
        assert_eq!(reply["code"], "mcp_live_state_unavailable");
        assert_eq!(std::fs::read(&own).unwrap(), committed);
        assert_eq!(
            std::fs::read(&foreign).unwrap(),
            br#"{"never-change-this-owner":{}}"#
        );
    }
}
