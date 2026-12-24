//! Standalone HTTP My Day routes backed by the real SQLite storage.v1 sidecar.

use super::*;

#[test]
fn myday_goal_round_trips_through_the_sqlite_authority() {
    let root = scratch("myday-sqlite-http");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let provider_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let start = request_with_body(
        server.address,
        "POST",
        "/api/v4/myday/goals",
        None,
        r#"{"text":"Publish the storage migration"}"#,
    );
    let created = success(&start);
    let id = created["goal"]["id"].as_str().unwrap();
    let path = format!("/api/v4/myday/goals/{id}");
    let connection = server
        .data_dir
        .parent()
        .unwrap()
        .join("storage-connection.json");
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    let foreign = "2:g-0000000000000001";
    let wrong_cursor =
        json!({"namespace":"myday.goal.v1","user_id":1,"prefix":"1:","after_key":foreign});
    let wrong_owner = json!({"namespace":"myday.goal.v1","user_id":1,"key":foreign});
    let wrong_write = json!({"namespace":"myday.goal.v1","user_id":1,"key":format!("1:{id}"),"expected_version":1,"value":{"owner":2,"id":id}});
    for (operation, payload) in [("record.list", wrong_cursor), ("record.get", wrong_owner)] {
        let error = storage
            .query(operation, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    let refused = storage
        .command(
            "record.put",
            wrong_write.as_object(),
            Some("myday-forged-write"),
            None,
        )
        .unwrap_err();
    assert_eq!(refused.code, "database_forbidden");
    let listed = success(&get(server.address, "/api/v4/myday/goals"));
    assert_eq!(listed["goals"][0]["id"], id);

    let routing = json!({
        "owner_user_id":1, "tenant_id":"", "expected_revision":0, "updated_at":1.0,
        "document":{
            "contract_version":"tofu.model-routing/v2", "revision":1,
            "creators":[{"creator_id":"local","name":"Local"}],
            "models":[{"creator_id":"local","model_id":"myday","display_name":"My Day","capabilities":["text"],"context_window":8192}],
            "providers":[{"provider_id":"local","name":"Local","scope":"local"}],
            "provider_accesses":[{"provider_access_id":"local","provider_id":"local","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"local","provider_access_id":"local","base_url":provider_url,"protocol":"local","priority":1,"enabled":true}],
            "credentials":[{"credential_id":"local","provider_access_id":"local","kind":"local_identity","enabled":true,"secret_reference":"","authorization":{"connection_ids":["local"],"models":[{"creator_id":"local","model_id":"myday"}]},"quota_policy":{}}],
            "offerings":[{"offering_id":"local","provider_access_id":"local","identity_state":"confirmed","model":{"creator_id":"local","model_id":"myday"},"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":1}],
            "deployments":[{"deployment_id":"local","offering_id":"local","connection_id":"local","wire_model_id":"myday","priority":1,"max_output_tokens":2048,"identity_confidence":"high","probe_status":"passed"}],
            "revocation_history":[]
        }
    });
    for (field, foreign) in [("owner_user_id", json!(2)), ("tenant_id", json!("other"))] {
        let mut forged = routing.clone();
        forged[field] = foreign;
        let error = storage
            .command(
                "model_routing.commit",
                forged.as_object(),
                Some(field),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden");
    }
    let model = storage
        .command(
            "model_routing.commit",
            routing.as_object(),
            Some("myday-model"),
            None,
        )
        .unwrap();
    assert_eq!(model["revision"], 1);
    let stale = storage
        .command(
            "model_routing.commit",
            routing.as_object(),
            Some("myday-model-stale"),
            None,
        )
        .unwrap_err();
    assert_eq!(stale.code, "database_conflict");
    let model = thread::spawn(move || {
        let (socket, _) = provider.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "), "{line}");
        let mut content_length = None;
        loop {
            line.clear();
            assert!(socket.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    content_length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut body = vec![0; content_length.unwrap()];
        socket.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert!(request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Publish the storage migration"));
        let response = json!({"choices":[{"message":{"content":r#"{"items":[{"text":"Verify the rollback plan"}]}"#},"finish_reason":"stop"}]}).to_string();
        write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
    });
    let response = request(server.address, "POST", &format!("{path}/decompose"));
    let goal = success(&response)["goal"].clone();
    model.join().unwrap();
    assert_eq!(goal["items"][0]["text"], "Verify the rollback plan");
    assert_eq!(goal["items"][0]["proposal"], "pending");
    assert_eq!(
        success(&get(server.address, "/api/v4/myday/goals"))["goals"][0],
        goal
    );
}

fn success(response: &str) -> Value {
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let payload: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    payload["data"].clone()
}
