//! Exercise the native HTTP status route against a controlled local ACP CLI.

use super::knowledge_batch_upload::json_response;
use super::*;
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
    let server = start_server_at_connection(
        root.clone(),
        json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
        }),
        |_, command| {
            command.env("PATH", executable_path);
        },
    );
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
}
