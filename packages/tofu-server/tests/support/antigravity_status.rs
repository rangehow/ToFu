//! Exercise the native HTTP status route against a controlled local ACP CLI.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;

#[test]
fn installed_antigravity_reports_its_verified_session_models() {
    let root = scratch("antigravity-status");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let tools = root.join("bin");
    std::fs::create_dir_all(&tools).unwrap();
    let cli = tools.join("agy");
    std::fs::write(
        &cli,
        r#"#!/bin/sh
while IFS= read -r request; do
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fixture-session","models":{"availableModels":[{"modelId":"fixture-acp-model","name":"Fixture ACP Model"}]}}}'
      ;;
    *) exit 70 ;;
  esac
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let previous = std::env::var_os("PATH").unwrap_or_default();
    let executable_path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&previous)))
            .unwrap();
    let connection = json!({
        "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
        "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
    });
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, command| {
        command.env("PATH", &executable_path);
    });
    let status = json_response(
        &request_with_token(server.address, "GET", "/api/v4/oauth/antigravity", None),
        200,
    );
    assert_eq!(status["data"]["state"], "ready");
    assert_eq!(
        status["data"]["models"],
        json!([{"id":"fixture-acp-model","name":"Fixture ACP Model"}]),
    );
    let cache = root.join("data/runtime-catalog-cache/antigravity_u1.json");
    let cached: Value = serde_json::from_slice(&std::fs::read(cache).unwrap()).unwrap();
    assert_eq!(cached["models"], status["data"]["models"]);

    let admin = "tofu_admin_antigravity_status_fixture";
    sidecar.seed(
        "credential.create",
        json!({
            "credential_id":"antigravity-status-admin","owner_user_id":1,"name":"Antigravity fixture admin",
            "prefix":"tofu_admin_","secret_hash":format!("{:x}", Sha256::digest(admin)),
            "scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        "antigravity-status-admin",
    );
    let multi_user_root = scratch("antigravity-status-multi-user");
    let multi_user =
        start_server_at_connection(multi_user_root.clone(), connection, |_, command| {
            command
                .env("PATH", &executable_path)
                .env("TOFU_AUTH_MODE", "multi-user");
        });
    let denied = json_response(
        &request_with_token(
            multi_user.address,
            "GET",
            "/api/v4/oauth/antigravity",
            Some(admin),
        ),
        200,
    );
    assert_eq!(denied["data"]["state"], "unsupported");
    assert!(!multi_user_root.join("data/runtime-catalog-cache").exists());
}

#[test]
fn sqlite_server_config_projects_only_bound_antigravity_catalog() {
    verify_bound_catalog(true);
}

#[test]
fn tofudb_server_config_projects_only_bound_antigravity_catalog() {
    verify_bound_catalog(false);
}

fn verify_bound_catalog(sqlite: bool) {
    let root = scratch("antigravity-config-catalog");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let port = match &sql {
        Some(sql) => sql.authority.port,
        None => native.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if sqlite {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    } else {
        connection["tenantId"] = json!(1);
    }
    let storage = swarm_dispatch::connect_authority(&root, &connection);
    let tools = root.join("bin");
    std::fs::create_dir_all(&tools).unwrap();
    let cli = tools.join("agy");
    let marker = root.join("cli-started");
    std::fs::write(
        &cli,
        "#!/bin/sh\n: > \"$TOFU_FIXTURE_AGY_MARKER\"\nexit 70\n",
    )
    .unwrap();
    std::fs::set_permissions(cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let system_path = std::env::var_os("PATH").unwrap_or_default();
    let executable_path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&system_path)))
            .unwrap();
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("PATH", executable_path)
            .env("TOFU_FIXTURE_AGY_MARKER", &marker);
    });
    let config = || {
        json_response(&get(server.address, "/api/v4/server-config"), 200)["data"]
            ["external_runtimes"]
            .clone()
    };
    // No bound Antigravity account: no antigravity entry may be projected.
    // (An OpenCode entry may appear when the host has the CLI installed.)
    assert!(
        config()
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["subscription"] != "antigravity"),
        "unbound antigravity must not project: {}",
        config()
    );

    let account = json!({
        "provider":"antigravity","account_id":format!("oa_{}", "1".repeat(32)),
        "subject_fingerprint":"a".repeat(64),"method":"local_cli","alias":"",
        "expires_at":1_700_000_000,"is_default":true,"secret_reference":"","credential_id":"",
    });
    let write_binding = |revision, accounts: Value, command: &str| {
        let mut aggregate = paper_podcast_reads::routing(server.address, false, revision);
        aggregate["document"]["subscription_accounts"] = accounts;
        let result = storage
            .command(
                "model_routing.commit",
                aggregate.as_object(),
                Some(command),
                None,
            )
            .unwrap();
        assert_eq!(result["revision"], revision);
    };
    write_binding(1, json!([account]), "seed-verified-legacy-binding");
    assert_eq!(config()[0]["refreshing"], true);
    assert_eq!(config()[0]["models"], json!([]));

    let cache = root.join("data/runtime-catalog-cache/antigravity_u1.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let models = json!([{"id":"fixture-acp-model","name":"Fixture ACP Model"}]);
    std::fs::write(
        &cache,
        json!({"subscription":"unrelated","models":models}).to_string(),
    )
    .unwrap();
    assert_eq!(config()[0]["refreshing"], true);
    std::fs::write(
        &cache,
        json!({
            "runtime":"acp","subscription":"antigravity","updated_at":1_700_000_000,"models":models,
        })
        .to_string(),
    )
    .unwrap();
    let antigravity_entries: Vec<Value> = config()
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["subscription"] == "antigravity")
        .cloned()
        .collect();
    assert_eq!(
        Value::Array(antigravity_entries),
        json!([{
            "runtime":"acp","subscription":"antigravity","label":"Antigravity (CLI)","brand":"antigravity",
            "connected":true,"availability":"no_route","refreshing":false,"models":models,
        }])
    );

    write_binding(2, json!([]), "remove-verified-legacy-binding");
    assert!(config()
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["subscription"] != "antigravity"));
    assert!(!marker.exists());
}
