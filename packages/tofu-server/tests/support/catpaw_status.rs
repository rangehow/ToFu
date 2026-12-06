//! Saved CatPaw Settings status through both configured authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const STATUS: &str = "/api/v4/providers/catpaw/local-import";
const OWNER_TOKEN: &str = "tofu_live_catpaw_saved_owner";

#[test]
fn sqlite_catpaw_status_reads_saved_connection_with_unrelated_bundle() {
    let root = scratch("catpaw-status-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    check(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        |operation, payload, receipt| {
            sidecar.seed(operation, payload, receipt);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_catpaw_status_reads_saved_connection_with_unrelated_bundle() {
    let root = scratch("catpaw-status-tofudb");
    let daemon = start_native_authority_for_owner(&root, 1, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &daemon);
    check(root, connection, |operation, payload, receipt| {
        client
            .command(operation, payload.as_object(), Some(receipt), None)
            .unwrap();
    });
}

fn check(root: PathBuf, connection: Value, mut seed: impl FnMut(&str, Value, &str)) {
    // Credential validation uses the same tenant as the chosen routing authority.
    let tenant = connection["tenantId"]
        .as_u64()
        .map(|tenant| tenant.to_string())
        .unwrap_or_default();
    seed(
        "credential.create",
        json!({
            "credential_id":"catpaw-saved-owner","owner_user_id":1,"tenant_id":tenant,
            "name":"CatPaw owner","prefix":"tofu_live_",
            "secret_hash":format!("{:x}", Sha256::digest(OWNER_TOKEN)),
            "scopes":["providers"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
        }),
        "catpaw-saved-owner",
    );
    let unrelated_bundle = root.join("bundles/unrelated-plugin/local_credentials");
    let server = start_server_at_connection(root, connection, |root, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_PROJECT_PATH", root);
    });
    let read = || {
        json_response(
            &request_with_token(server.address, "GET", STATUS, Some(OWNER_TOKEN)),
            200,
        )["data"]
            .clone()
    };
    assert_eq!(
        read(),
        json!({"available":false,"connected":false,"installed":false,"model_count":0,"revision":0})
    );

    let mut routing = super::paper_podcast_reads::routing("127.0.0.1:1".parse().unwrap(), false, 1);
    routing["tenant_id"] = json!(tenant);
    routing["document"]["providers"][0]["brand"] = json!("catpaw");
    seed("model_routing.commit", routing, "catpaw-saved-routing");
    let connected =
        json!({"available":false,"connected":true,"installed":false,"model_count":1,"revision":1});
    assert_eq!(read(), connected);

    std::fs::create_dir_all(unrelated_bundle).unwrap();
    assert_eq!(read(), connected);
    let head = request_with_token(server.address, "HEAD", STATUS, Some(OWNER_TOKEN));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    json_response(&request(server.address, "GET", STATUS), 401);
}
