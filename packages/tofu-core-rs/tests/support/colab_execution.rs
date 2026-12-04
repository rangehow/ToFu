use super::*;

#[test]
fn resident_colab_execution_reconciles_a_lost_reply_without_replaying_code() {
    use tofu_core_rs::engine::provider_routing::fernet_encrypt;
    use tofu_resource_fabric::{changes, colab, colab_execution};

    let root = unique_test_dir("colab-execution");
    let data = root.join("data");
    let config = data.join("config");
    fs::create_dir_all(&config).unwrap();
    let key = URL_SAFE.encode([7u8; 32]);
    fs::write(config.join(".secret_encryption.key"), &key).unwrap();
    fs::write(
        config.join("colab-oauth.json"),
        json!({
            "client_id":"colab-client", "client_secret":"fixture-client-secret",
            "redirect_uri":"https://tofu.example/api/v4/resources/colab/oauth/callback",
        })
        .to_string(),
    )
    .unwrap();

    // The standalone native MCP process boundary uses the same real wire
    // protocol as production. No fixture performs actual cloud work.
    let mcp_host = root.join("tofu-mcp-host");
    fs::write(&mcp_host, r#"#!/bin/sh
test "$1" = --native-network-owner && test "$2" = 7 || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"native_colab_refresh"'*'"owner_user_id":7'*'refresh_token=fixture-refresh'*)
      printf r >> "$4/requests"
      printf '{"id":%s,"result":{"access_token":"fresh-fixture-bearer","refresh_token":"rotated-refresh","expires_in":3600,"token_type":"Bearer"}}\n' "$id";;
    *'"method":"native_colab_cell"'*'"bearer":"fresh-fixture-bearer"'*'"runtime":"runtimes/assigned"'*'"probe":false'*)
      printf e >> "$4/requests"
      printf '{"id":%s,"error":{"kind":"unavailable","message":"fixture lost response"}}\n' "$id";;
    *'"method":"native_colab_cell"'*'"bearer":"fresh-fixture-bearer"'*'"runtime":"runtimes/assigned"'*'"probe":true'*)
      case "$line" in *'print(2+2)'*) exit 8;; esac
      printf p >> "$4/requests"
      printf '{"id":%s,"result":{"state":"succeeded","output":null,"kernel_closed":true}}\n' "$id";;
    *) printf '{"id":%s,"result":null}\n' "$id";;
  esac
done
"#).unwrap();
    fs::set_permissions(&mcp_host, fs::Permissions::from_mode(0o755)).unwrap();

    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let storage = root.join("storage.json");
    db.write_storage_config(&storage);
    let client = db.client();
    let grant = "fixture-grant";
    let conversation = "colab-proof";
    let allocation = "rch-0123456789abcdef0123456789abcdef";
    let encoded = json!({
        "version":1, "record_id":grant, "owner_user_id":OWNER_ID, "purpose":colab::SECRET_PURPOSE,
        "value":json!({"access":"expired-fixture-bearer","refresh":"fixture-refresh","expires_at":0}).to_string(),
    });
    let sealed = fernet_encrypt(
        key.as_bytes(),
        encoded.to_string().as_bytes(),
        [1u8; 16],
        100,
    )
    .unwrap();
    for (namespace, key, value) in [
        (
            colab::AUTHORIZATION_NAMESPACE,
            OWNER_ID.to_string(),
            json!({
                "pending":null,"grant":{"id":grant,"client_id":"colab-client","sealed_tokens":sealed},
            }),
        ),
        (
            changes::NAMESPACE,
            changes::change_key(OWNER_ID, allocation),
            json!({
                "owner":OWNER_ID,"id":allocation,"base_revision":0,"conversation_id":conversation,
                "intent":{"operation":"prepare_colab"},
                "settlement":{"state":"colab","allocation":{"phase":"ready", "grant_id":grant,
                    "runtime":{"name":"runtimes/assigned","runtimeSpec":{"variant":"VARIANT_CPU","accelerator":"NONE","shape":"SHAPE_STANDARD"}},
                    "outcome":"reused","approver":null}},
            }),
        ),
    ] {
        client.command("record.put", json!({
            "namespace":namespace,"key":key,"user_id":OWNER_ID,"value":value,"expected_version":0,
        }).as_object(), None, None).unwrap();
    }

    let provider_client = db.client();
    let recovery_turn = Arc::new(AtomicBool::new(false));
    let provider_recovery = Arc::clone(&recovery_turn);
    let execute_sent = AtomicBool::new(false);
    let probe_sent = AtomicBool::new(false);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert!(request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|spec| spec["function"]["name"] == "resource_execute"));
        assert!(!request.to_string().contains("fixture-bearer"));
        let reconcile = provider_recovery.load(Ordering::SeqCst);
        let already_sent = if reconcile {
            &probe_sent
        } else {
            &execute_sent
        };
        let response = if already_sent.swap(true, Ordering::SeqCst) {
            format!(
                "{}{}",
                sse_text("Checked the Colab receipt."),
                sse_finish("stop")
            )
        } else {
            let arguments = if reconcile {
                let stored = provider_client.query("record.list",json!({
                    "namespace":colab_execution::NAMESPACE,"prefix":format!("{OWNER_ID}:"),"user_id":OWNER_ID,"limit":10,
                }).as_object(),None,None).unwrap();
                json!({"run_id":stored[0]["value"]["id"]})
            } else {
                json!({"allocation_id":allocation,"code":"print(2+2)"})
            };
            format!(
                "{}{}",
                sse_tool_call_at(
                    0,
                    if reconcile {
                        "probe-colab"
                    } else {
                        "start-colab"
                    },
                    "resource_execute",
                    &arguments.to_string()
                ),
                sse_finish("tool_calls")
            )
        };
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        let _ = sse_chunk(&mut socket, &(response + "data: [DONE]\n\n"));
        let _ = socket.write_all(b"0\r\n\r\n");
    });

    let control = root.join("control.json");
    let log = root.join("resident.log");
    let spawn = || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-engine"))
            .args(["serve", "--storage-config"])
            .arg(&storage)
            .arg("--data-root")
            .arg(&data)
            .arg("--control-file")
            .arg(&control)
            .arg("--mcp-host-bin")
            .arg(&mcp_host)
            .arg("--provider-base-url")
            .arg(provider.base_url())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(File::create(&log).unwrap()))
            .spawn()
            .unwrap();
        let readiness = wait_for_ready_line(&mut child, &log);
        ResidentChild {
            child,
            readiness,
            stderr_path: log.clone(),
        }
    };
    let child = spawn();
    let (_, _, first) = enqueue_turn(
        &client,
        conversation,
        "Run the approved Colab allocation.",
        json!({"model":"gpt-4.1"}),
        "colab-run",
    );
    let terminal = |task: &str| {
        wait_until("Colab attempt terminal", || {
            let job = read_worker_job(&client, task);
            matches!(
                job["status"].as_str(),
                Some("succeeded" | "failed" | "cancelled")
            )
            .then_some(job)
        })
    };
    terminal(&first);
    assert_eq!(fs::read(config.join("requests")).unwrap(), b"re");
    child.terminate_and_expect_clean_exit();
    let child = spawn();
    recovery_turn.store(true, Ordering::SeqCst);
    let (_, _, second) = enqueue_turn(
        &client,
        conversation,
        "Check the receipt.",
        json!({"model":"gpt-4.1"}),
        "colab-check",
    );
    assert_eq!(terminal(&second)["status"], "succeeded");
    assert_eq!(fs::read(config.join("requests")).unwrap(), b"rep");
    let runs = client.query("record.list", json!({
        "namespace":colab_execution::NAMESPACE,"prefix":format!("{OWNER_ID}:"),"user_id":OWNER_ID,"limit":10,
    }).as_object(), None, None).unwrap();
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(runs[0]["value"]["result"]["state"], "succeeded");
    assert!(runs[0]["value"]["result"]["output"].is_null());
    assert_eq!(runs[0]["value"]["result"]["kernel_closed"], true);
    assert!(!runs[0]["value"].to_string().contains("print(2+2)"));
    eprintln!(
        "Colab metadata-only run record: {} JSON bytes",
        runs[0]["value"].to_string().len()
    );
    child.terminate_and_expect_clean_exit();
    drop(provider);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}
