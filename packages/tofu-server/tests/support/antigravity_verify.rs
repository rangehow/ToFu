//! Exercise CLI possession proof and its native model-routing binding.
use super::{knowledge_batch_upload::json_response, *};
use std::os::unix::fs::PermissionsExt;

#[test]
fn sqlite_antigravity_verification_and_logout_maintain_one_host_account() {
    verify_host_account(true);
}

#[test]
fn tofudb_antigravity_verification_and_logout_maintain_one_host_account() {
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
    let advertise_logout = tools.join(".advertise-logout");
    let acknowledged_logout = tools.join(".acknowledged-logout");
    let advertise_login = tools.join(".advertise-login");
    let acknowledge_and_sign_in = tools.join(".sign-in");
    let attempted_login = tools.join(".attempted-login");
    let pause_login = tools.join(".pause-login");
    let prompt_receipt = tools.join(".prompt-receipt");
    let fail_prompt = tools.join(".fail-prompt");
    let cache = root.join("data/runtime-catalog-cache/antigravity_u1.json");
    std::fs::write(
        &cli,
        r#"#!/bin/sh
id=0
while IFS= read -r request; do
  id=$((id + 1))
  case "$request" in
    *'"method":"initialize"'*)
      if [ -e "${0%/*}/.advertise-login" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"oauth-personal","type":"agent"}]}}'
      elif [ -e "${0%/*}/.advertise-logout" ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"auth":{"logout":{}}}}}'
      else
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
      fi
      ;;
    *'"method":"session/new"'*)
      if [ -e "${0%/*}/.require-login" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"fixture-session","models":{"availableModels":[{"modelId":"bound-acp-model","name":"Bound ACP Model"}]}}}\n' "$id"
      fi
      ;;
    *'"method":"authenticate"'*'"methodId":"oauth-personal"'*)
      [ "$DISPLAY" = "tofu-test-display" ] || exit 71
      [ -z "$TOFU_TEST_UNRELATED_SECRET" ] || exit 72
      printf '%s\n' "$$" > "${0%/*}/.attempted-login"
      if [ -e "${0%/*}/.pause-login" ]; then
        exec sleep 45
      fi
      if [ -e "${0%/*}/.sign-in" ]; then
        rm "${0%/*}/.require-login"
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"logout"'*)
      : > "${0%/*}/.acknowledged-logout"
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{}}'
      ;;
    *'"method":"session/prompt"'*)
      [ -z "$DISPLAY" ] || exit 73
      printf '%s\n' "$request" > "${0%/*}/.prompt-receipt"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"foreign-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"unexpected"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Native reply."}}}}'
      if [ -e "${0%/*}/.fail-prompt" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"refusal"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      fi
      ;;
    *) exit 70 ;;
  esac
done
"#,
    ).unwrap();
    std::fs::set_permissions(cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let isolated_home = root.join("home");
    std::fs::create_dir_all(&isolated_home).unwrap();
    let system_path = std::env::var_os("PATH").unwrap_or_default();
    let executable_path = std::env::join_paths(std::iter::once(tools).chain(
        std::env::split_paths(&system_path).filter(|dir| {
            !dir.join("opencode").exists()
                && !dir.join("agy").exists()
                && !dir.join("antigravity").exists()
        }),
    ))
    .unwrap();
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("HOME", &isolated_home)
            .env("XDG_CONFIG_HOME", isolated_home.join(".config"))
            .env("PATH", &executable_path)
            .env("DISPLAY", "tofu-test-display")
            .env("TOFU_TEST_UNRELATED_SECRET", "synthetic-credential");
    });

    let request = |action: &str, origin: &str, data: &str, status| {
        let suffix = if action.is_empty() {
            String::new()
        } else {
            format!("/{action}")
        };
        let mut socket = TcpStream::connect(server.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        write!(socket, "POST /api/v4/oauth/antigravity{suffix} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", server.address, data.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        json_response(&response, status)
    };
    let origin = format!("http://{}", server.address);
    request("verify", "http://foreign.invalid", "", 401);
    request("verify", "", "", 403);
    request("verify", &origin, "{}", 400);
    let payload = request("verify", &origin, "", 200);
    assert_eq!(payload["data"]["state"], "ready");
    let account = &payload["data"]["account"]["account_id"];
    assert!(account.as_str().unwrap().starts_with("oa_"));
    assert_eq!(payload["data"]["quota"]["reason"], "cli_usage_only");
    let repeated = request("verify", &origin, "", 200);
    assert_eq!(&repeated["data"]["account"]["account_id"], account);
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(
        options["data"]["external_runtimes"][0]["models"][0]["id"],
        "bound-acp-model"
    );
    assert!(cache.is_file());
    std::fs::write(&require_login, "").unwrap();
    let logged_out = request("verify", &origin, "", 200);
    assert_eq!(logged_out["data"]["state"], "login_required");
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(options["data"]["external_runtimes"], json!([]));
    assert!(!cache.exists());
    request("login", "http://foreign.invalid", "", 401);
    request("login", "", "", 403);
    let login = request("login", &origin, "", 200);
    assert_eq!(login["data"]["state"], "login_required");
    assert_ne!(login["data"]["browser_login_available"], true);
    assert!(!attempted_login.exists());
    let message = r#"{"prompt":"  single CLI prompt  "}"#;
    request("", "http://foreign.invalid", message, 401);
    request("", "", message, 403);
    request("", &origin, r#"{"prompt":"hi","cwd":"/"}"#, 400);
    let prompt = request("", &origin, message, 200);
    assert_eq!(prompt["data"]["state"], "login_required");
    assert!(!prompt_receipt.exists());
    std::fs::write(&advertise_login, "").unwrap();
    let status = json_response(&get(server.address, "/api/v4/oauth/antigravity"), 200);
    assert_eq!(status["data"]["browser_login_available"], true);
    assert!(!attempted_login.exists());
    let login = request("login", &origin, "", 200);
    assert_eq!(login["data"]["state"], "login_required");
    assert_eq!(login["data"]["browser_login_available"], true);
    assert!(attempted_login.is_file());
    std::fs::remove_file(&attempted_login).unwrap();

    std::fs::write(&pause_login, "").unwrap();
    let mut socket = TcpStream::connect(server.address).unwrap();
    write!(
        socket,
        "POST /api/v4/oauth/antigravity/login HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        server.address
    )
    .unwrap();
    let wait_until = |condition: &dyn Fn() -> bool, message: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "{message}");
            thread::sleep(Duration::from_millis(20));
        }
    };
    wait_until(
        &|| std::fs::read_to_string(&attempted_login).is_ok_and(|pid| !pid.trim().is_empty()),
        "CLI did not start authentication",
    );
    let cli_process =
        PathBuf::from("/proc").join(std::fs::read_to_string(&attempted_login).unwrap().trim());
    assert!(cli_process.exists());
    drop(socket);
    wait_until(
        &|| !cli_process.exists(),
        "closing the Settings request did not reap the CLI",
    );
    std::fs::remove_file(&attempted_login).unwrap();
    std::fs::remove_file(pause_login).unwrap();

    std::fs::write(acknowledge_and_sign_in, "").unwrap();
    let login = request("login", &origin, "", 200);
    assert_eq!(login["data"]["state"], "ready");
    assert_eq!(login["data"]["models"][0]["id"], "bound-acp-model");
    assert!(attempted_login.is_file());
    assert!(!cache.exists());
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(options["data"]["external_runtimes"], json!([]));
    std::fs::remove_file(&attempted_login).unwrap();
    assert_eq!(request("login", &origin, "", 200)["data"]["state"], "ready");
    assert!(!attempted_login.exists());
    std::fs::remove_file(advertise_login).unwrap();
    let prompt = request("", &origin, message, 200);
    assert_eq!(prompt["data"]["state"], "ready");
    assert_eq!(prompt["data"]["text"], "Native reply.");
    let wire: Value = serde_json::from_slice(&std::fs::read(prompt_receipt).unwrap()).unwrap();
    assert_eq!(
        wire["params"],
        json!({"sessionId":"fixture-session","prompt":[{"type":"text","text":"  single CLI prompt  "}]})
    );
    std::fs::write(fail_prompt, "").unwrap();
    let prompt = request("", &origin, message, 200);
    assert_eq!(prompt["data"]["state"], "unavailable");
    assert!(prompt["data"]["text"].is_null());
    assert!(!cache.exists());
    assert_eq!(
        request("verify", &origin, "", 200)["data"]["state"],
        "ready"
    );
    assert_eq!(
        request("logout", &origin, "", 200)["data"]["state"],
        "unavailable"
    );
    assert!(!acknowledged_logout.exists());
    assert!(cache.is_file());
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(options["data"]["external_runtimes"][0]["connected"], true);

    std::fs::write(advertise_logout, "").unwrap();
    assert_eq!(
        request("logout", &origin, "", 200)["data"]["state"],
        "login_required"
    );
    assert!(acknowledged_logout.is_file());
    assert!(!cache.exists());
    let options = json_response(&get(server.address, "/api/v4/server-config"), 200);
    assert_eq!(options["data"]["external_runtimes"], json!([]));
}
