//! Read saved provider Settings status through both configured authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const STATUS: &str = "/api/v4/providers/catpaw/local-import";
const MATRIX_STATUS: &str = "/api/v4/providers/fixture/probe-cells/status";
const OWNER_TOKEN: &str = "tofu_live_catpaw_saved_owner";

#[test]
fn sqlite_catpaw_status_reads_saved_connection_with_unrelated_bundle() {
    in_sqlite(check_catpaw);
}

#[test]
fn sqlite_provider_probe_reports_an_interrupted_owned_snapshot() {
    in_sqlite(check_probe);
}

fn in_sqlite(check: fn(PathBuf, Value, &mut dyn FnMut(&str, Value, &str))) {
    let root = scratch("provider-settings-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    check(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        &mut |operation, payload, receipt| {
            sidecar.seed(operation, payload, receipt);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_catpaw_status_reads_saved_connection_with_unrelated_bundle() {
    in_tofudb(check_catpaw);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_provider_probe_reports_an_interrupted_owned_snapshot() {
    in_tofudb(check_probe);
}

#[cfg(target_os = "linux")]
fn in_tofudb(check: fn(PathBuf, Value, &mut dyn FnMut(&str, Value, &str))) {
    let root = scratch("provider-settings-tofudb");
    let daemon = start_native_authority_for_owner(&root, 1, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &daemon);
    check(root, connection, &mut |operation, payload, receipt| {
        client
            .command(operation, payload.as_object(), Some(receipt), None)
            .unwrap();
    });
}

fn start_signed(
    root: PathBuf,
    connection: Value,
    seed: &mut dyn FnMut(&str, Value, &str),
) -> (RunningServer, String) {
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
    let server = start_server_at_connection(root, connection, |root, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_PROJECT_PATH", root);
    });
    (server, tenant)
}

fn check_catpaw(root: PathBuf, connection: Value, seed: &mut dyn FnMut(&str, Value, &str)) {
    let unrelated_bundle = root.join("bundles/unrelated-plugin/local_credentials");
    let (server, tenant) = start_signed(root, connection, seed);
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

fn check_probe(root: PathBuf, connection: Value, seed: &mut dyn FnMut(&str, Value, &str)) {
    let cache_dir = root.join("data/config/probe_cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    // The legacy probe cache name is the first 16 hex characters of SHA-1("u1_fixture").
    let path = cache_dir.join("6e3ea9bb57b4994f.json");
    let (server, tenant) = start_signed(root, connection, seed);

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let mut routing = super::paper_podcast_reads::routing(provider.local_addr().unwrap(), false, 1);
    routing["tenant_id"] = json!(tenant);
    seed("model_routing.commit", routing, "provider-probe-routing");
    let poll = || {
        json_response(
            &request_with_token(server.address, "GET", MATRIX_STATUS, Some(OWNER_TOKEN)),
            200,
        )["data"]
            .clone()
    };
    assert_eq!(poll(), json!({"status":"none"}));

    let snapshot = json!({
        "probe_schema_version":2,"provider_id":"u1_fixture","credential_ids":["fixture"],
        "status":"running","started_at":1,"finished_at":null,"total":2,"done_count":1,
        "cells":{"0::fixture-voice-wire":{"credential_id":"fixture","status":"ok"}},
        "summary":{"ok":1,"disable":0},"error":null,
    });
    let original = snapshot.to_string();
    std::fs::write(&path, &original).unwrap();
    let interrupted = poll();
    assert_eq!(interrupted["status"], "error");
    assert!(interrupted["error"]
        .as_str()
        .unwrap()
        .contains("interrupted"));
    assert_eq!(interrupted["cells"], json!({}));
    assert_eq!(poll(), interrupted);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    let mut unrelated = snapshot.clone();
    unrelated["credential_ids"] = json!(["missing-from-current-roster"]);
    std::fs::write(&path, unrelated.to_string()).unwrap();
    assert_eq!(poll(), json!({"status":"none"}));
    let mut moved = snapshot.clone();
    moved["provider_id"] = json!("some-other-provider");
    std::fs::write(&path, moved.to_string()).unwrap();
    assert_eq!(poll(), json!({"status":"none"}));

    let mut completed = snapshot;
    completed["status"] = json!("done");
    completed["finished_at"] = json!(2);
    completed["done_count"] = json!(2);
    std::fs::write(&path, completed.to_string()).unwrap();
    assert_eq!(poll()["status"], "done");
    assert_eq!(
        provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
