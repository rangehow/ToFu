//! Exercise CLI possession proof and its native model-routing binding.
use super::{knowledge_batch_upload::json_response, *};
use std::os::unix::fs::PermissionsExt;

#[test]
fn sqlite_antigravity_verification_records_one_host_account() {
    verify_host_account(true);
}

#[test]
fn tofudb_antigravity_verification_records_one_host_account() {
    verify_host_account(false);
}

fn verify_host_account(sqlite: bool) {
    let root = scratch("antigravity-native-verification");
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
    let tools = root.join("bin");
    std::fs::create_dir_all(&tools).unwrap();
    let cli = tools.join("agy");
    let require_login = tools.join(".require-login");
    let cache = root.join("data/runtime-catalog-cache/antigravity_u1.json");
    std::fs::write(
        &cli,
        r#"#!/bin/sh
while IFS= read -r request; do
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
      ;;
    *'"method":"session/new"'*)
      if [ -e "${0%/*}/.require-login" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}'
      else
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"fixture-session","models":{"availableModels":[{"modelId":"bound-acp-model","name":"Bound ACP Model"}]}}}'
      fi
      ;;
    *) exit 70 ;;
  esac
done
"#,
    ).unwrap();
    std::fs::set_permissions(cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let system_path = std::env::var_os("PATH").unwrap_or_default();
    let executable_path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&system_path)))
            .unwrap();
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("PATH", executable_path);
    });

    let request = |origin: &str, data: &str, status| {
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        write!(socket, "POST /api/v4/oauth/antigravity/verify HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", server.address, data.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        json_response(&response, status)
    };
    let origin = format!("http://{}", server.address);
    request("http://foreign.invalid", "", 401);
    request("", "", 403);
    request(&origin, "{}", 400);
    let payload = request(&origin, "", 200);
    assert_eq!(payload["data"]["state"], "ready");
    let account = &payload["data"]["account"]["account_id"];
    assert!(account.as_str().unwrap().starts_with("oa_"));
    assert_eq!(payload["data"]["quota"]["reason"], "cli_usage_only");
    let repeated = request(&origin, "", 200);
    assert_eq!(&repeated["data"]["account"]["account_id"], account);
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(
        options["data"]["external_runtimes"][0]["models"][0]["id"],
        "bound-acp-model"
    );
    assert!(cache.is_file());
    std::fs::write(require_login, "").unwrap();
    let logged_out = request(&origin, "", 200);
    assert_eq!(logged_out["data"]["state"], "login_required");
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(options["data"]["external_runtimes"], json!([]));
    assert!(!cache.exists());
}
