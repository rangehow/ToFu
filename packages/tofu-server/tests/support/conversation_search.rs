//! Public conversation search backed by the actual asynchronous Turn indexes.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const SEARCH: &str = "/api/v4/conversations/search";
const CATALOG: &str = "/api/v4/conversations";
const QUERY: &str = "saffrontrail";

#[test]
fn public_conversation_search_from_sqlite() {
    let root = scratch("conversation-search-sqlite");
    let mut config = tofu_sql_authority::backend::Config::for_data_dir(root.join("sql"));
    config.turn_search_backfill_delay_s = 0.0;
    let sidecar = manual_compaction_sql::Sidecar::start_with_config(config);
    seed_other(|op, body, id| sidecar.seed(op, body, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    seed(
        &root,
        &owner,
        1,
        "owned-transcript",
        "saffrontrail appears in this conversation",
    );
    seed(&root, &owner, 1, "another-owned", "Independent catalog row");
    seed(
        &root,
        &foreign,
        2,
        "foreign-transcript",
        "saffrontrail and foreignonly appear here",
    );
    let config = read_connection_file(&root.join("search-storage-1.json")).unwrap();
    let client = StorageV2Client::new(config).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    for operation in [
        "conversation.delete",
        "conversation.restore",
        "conversation.clone",
    ] {
        let mut payload =
            json!({"conv_id":"owned-transcript","user_id":1,"tenant_id":"test-tenant"});
        if operation == "conversation.clone" {
            payload["destination_conv_id"] = json!("unexpected-copy");
        }
        let result = client.command(operation, payload.as_object(), Some(operation), None);
        assert_eq!(
            result.unwrap_err().code,
            "database_forbidden",
            "{operation}"
        );
    }
    let server = start_server_at_connection(root, owner, |_, _| {});
    let other = start_server_at_connection(
        scratch(&format!("{}-foreign-search", server.address.port())),
        foreign,
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    verify_hit(server.address, None, "owned-transcript", false);
    verify_hit(other.address, Some(OTHER_KEY), "foreign-transcript", false);
    let response = get(server.address, &format!("{SEARCH}?q=foreignonly"));
    let data = json_response(&response, 200)["data"].clone();
    assert_eq!(data["coverage"], "ready");
    assert_eq!(data["items"], json!([]));
    assert_owner_lifecycle(server.address);
    verify_catalog_cache(server.address);
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn public_conversation_search_from_tofu_db() {
    let root = scratch("conversation-search-tofudb");
    let authority = start_native_authority(&root, true);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    seed(
        &root,
        &connection,
        1,
        "owned-transcript",
        "saffrontrail appears in this conversation",
    );
    seed(
        &root,
        &connection,
        1,
        "another-owned",
        "Independent catalog row",
    );
    let server = start_server_at_connection(root, connection, |_, _| {});
    verify_hit(server.address, None, "owned-transcript", true);
    verify_catalog_cache(server.address);
}

fn verify_catalog_cache(address: SocketAddr) {
    let page_path = format!("{CATALOG}?meta=1&limit=1");
    let before = get(address, &page_path);
    let before_data = json_response(&before, 200)["data"].clone();
    assert_eq!(before_data["page"]["totalCount"], 2);
    assert_eq!(before_data["page"]["hasMore"], true);
    assert_eq!(response_header(&before, "x-total-count"), "2");
    let etag = response_header(&before, "etag");
    assert!(conditional_get(address, &page_path, etag).starts_with("HTTP/1.1 304 "));

    let full = json_response(&get(address, CATALOG), 200);
    let hidden = full["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] != before_data["items"][0]["id"])
        .unwrap()["id"]
        .as_str()
        .unwrap();
    json_response(
        &request(address, "DELETE", &format!("{CATALOG}/{hidden}")),
        200,
    );

    let read = get(address, &page_path);
    let after = json_response(&read, 200)["data"].clone();
    assert_eq!(before_data["items"], after["items"]);
    assert_eq!(after["page"]["totalCount"], 1);
    assert_eq!(after["page"]["hasMore"], false);
    assert_eq!(response_header(&read, "x-total-count"), "1");
    let refreshed = conditional_get(address, &page_path, etag);
    assert_eq!(json_response(&refreshed, 200)["data"], after);
    let current_etag = response_header(&refreshed, "etag");
    assert_ne!(current_etag, etag);
    assert!(conditional_get(address, &page_path, current_etag).starts_with("HTTP/1.1 304 "));

    let restored = json_response(
        &request(address, "POST", &format!("{CATALOG}/{hidden}/restore")),
        200,
    );
    assert_eq!(restored["data"]["restored"], true);
    assert_eq!(restored["data"]["turnCount"], 1);
    json_response(
        &request(address, "POST", &format!("{CATALOG}/{hidden}/restore")),
        409,
    );
    let clone = request_with_body(
        address,
        "POST",
        &format!("{CATALOG}/{hidden}/clone"),
        None,
        r#"{"conversationId":"catalog-copy","title":"Retained copy"}"#,
    );
    let clone = json_response(&clone, 200);
    assert_eq!(clone["data"]["conversationId"], "catalog-copy");
    assert_eq!(clone["data"]["turnCount"], 1);
    let reopened = json_response(&get(address, CATALOG), 200);
    assert_eq!(reopened["data"]["page"]["totalCount"], 3);
    assert!(reopened["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| { item["id"] == "catalog-copy" && item["title"] == "Retained copy" }));
}

fn assert_owner_lifecycle(address: SocketAddr) {
    let foreign = format!("{CATALOG}/foreign-transcript");
    json_response(&request(address, "DELETE", &foreign), 404);
    json_response(
        &request(address, "POST", &format!("{foreign}/restore")),
        404,
    );
    let clone = request_with_body(
        address,
        "POST",
        &format!("{foreign}/clone"),
        None,
        r#"{"conversationId":"foreign-copy"}"#,
    );
    json_response(&clone, 404);
}

fn response_header<'a>(response: &'a str, name: &str) -> &'a str {
    response
        .split("\r\n\r\n")
        .next()
        .unwrap()
        .lines()
        .find_map(|line| {
            let (field, value) = line.split_once(':')?;
            field.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .unwrap()
}

fn conditional_get(address: SocketAddr, path: &str, etag: &str) -> String {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: test\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn seed(root: &Path, connection: &Value, owner: u64, conversation: &str, text: &str) {
    let file = root.join(format!("search-storage-{owner}.json"));
    std::fs::write(&file, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let turn_id = format!("{conversation}-message");
    let turn = client.command(
        "turn.append_settled",
        json!({
            "user_id":owner,"conversation_id":conversation,"command_id":turn_id,"turn_id":turn_id,
            "actor":"human","projection":{"content":text},
            "conversation_defaults":{"allowCreate":true,"title":"Unrelated headline"},
        }).as_object(),
        Some(&turn_id),
        None,
    ).unwrap();
    assert_eq!(turn["turn"]["turnId"], turn_id);
}

fn verify_hit(
    address: SocketAddr,
    authorization: Option<&str>,
    conversation: &str,
    deferred_native_projection: bool,
) {
    let path = format!("{SEARCH}?q={QUERY}");
    let deadline = Instant::now() + Duration::from_secs(15);
    let data = loop {
        let response = request_with_token(address, "GET", &path, authorization);
        if deferred_native_projection && response.starts_with("HTTP/1.1 503 ") {
            // Standalone TofuDB publishes storage readiness while its
            // configured search projection is still opening in the background.
            let problem = json_response(&response, 503);
            assert_eq!(problem["code"], "service_unavailable", "{response}");
            assert_eq!(problem["detail"], "database_unavailable", "{response}");
            assert_eq!(problem["instance"], SEARCH, "{response}");
        } else {
            let data = json_response(&response, 200)["data"].clone();
            if data["coverage"] == "ready"
                && data["items"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            {
                break data;
            }
        }
        assert!(
            Instant::now() < deadline,
            "search never published its Turn: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(data["nextCursor"], Value::Null);
    let items = data["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{data}");
    let hit = &items[0];
    assert_eq!(hit["id"], conversation);
    assert_eq!(hit["matchField"], "content");
    assert_eq!(hit["matchRole"], "user");
    assert_eq!(hit["matchTurnId"], format!("{conversation}-message"));
    assert!(hit["matchTurnOrdinal"].is_i64());
    assert!(hit["matchSnippet"].as_str().unwrap().contains(QUERY));
    assert_eq!(hit["conversation"]["id"], conversation);
    assert!(hit["conversation"].get("messages").is_none());
}

#[test]
fn sqlite_sync_snapshot_returns_owned_turns_and_missing_conversations() {
    let root = scratch("conversation-sync-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    seed(&root, &owner, 1, "owned-sync", "first owned message");
    seed(
        &root,
        &foreign,
        2,
        "foreign-sync",
        "private foreign message",
    );
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(root, owner, |_, _| {});
    let fetch = |suffix: &str, status| {
        json_response(
            &get(server.address, &format!("/api/v4/conversations/{suffix}")),
            status,
        )
    };
    let full = fetch("owned-sync/sync", 200);
    assert_eq!(full["contract"], "tofu.conversation-sync.snapshot/v1");
    assert_eq!(full["scope"]["ownerId"], 1);
    assert_eq!(full["conversationId"], "owned-sync");
    assert!(full["cursor"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(full["turns"].as_array().unwrap().len(), 1);
    assert_eq!(full["turns"][0]["turnId"], "owned-sync-message");

    let bounded = fetch(
        "owned-sync/sync?turnWindow=tail-96&windowLimit=1&artifactHint=has-any",
        200,
    );
    assert_eq!(bounded["turns"], full["turns"]);
    assert_eq!(bounded["turnWindow"]["totalTurns"], 1);
    assert_eq!(bounded["hasArtifacts"], false);
    fetch("missing-sync/sync", 404);
    fetch("foreign-sync/sync", 404);

    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    for payload in [
        json!({"conversation_id":"foreign-sync", "user_id":2}),
        json!({"conversation_id":"owned-sync", "user_id":1, "tenant_id":"another-tenant"}),
    ] {
        let error = storage
            .query("turn.sync.snapshot", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{payload}");
    }
    let implicitly_scoped = json!({"conversation_id":"owned-sync"});
    let snapshot = storage
        .query(
            "turn.sync.snapshot",
            implicitly_scoped.as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(snapshot["conversationId"], "owned-sync");

    let cursor = full["cursor"].as_str().unwrap();
    let sequence = full["syncSeq"].as_u64().unwrap();
    let history = fetch(
        &format!("owned-sync/turns/history?laneId=main&syncSeq={sequence}&cursor={cursor}"),
        200,
    );
    assert_eq!(history["turns"], full["turns"]);
    assert_eq!(history["cursor"], cursor);
    let rounds = fetch(
        &format!("owned-sync/turns/rounds?laneId=main&syncSeq={sequence}"),
        200,
    );
    assert_eq!(rounds["entries"][0]["turnId"], "owned-sync-message");
    assert_eq!(rounds["entries"][0]["roundNumber"], 1);
    fetch(
        &format!("foreign-sync/turns/history?laneId=main&syncSeq={sequence}"),
        404,
    );
    fetch(
        &format!("foreign-sync/turns/rounds?laneId=main&syncSeq={sequence}"),
        404,
    );

    let mut socket = TcpStream::connect(server.address).unwrap();
    socket
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    write!(socket, "GET /api/v4/conversations/owned-sync/events?after={cursor} HTTP/1.1\r\nHost: test\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 200 "), "{line}");
    loop {
        line.clear();
        assert_ne!(
            stream.read_line(&mut line).unwrap(),
            0,
            "SSE response closed before its body"
        );
        if line == "\r\n" {
            break;
        }
    }
    for (owner, conversation, turn_id) in [
        (2, "foreign-sync", "foreign-sync-after-open"),
        (1, "owned-sync", "owned-sync-after-open"),
    ] {
        let operation = "turn.append_settled";
        let payload = json!({
            "user_id":owner,"conversation_id":conversation,"command_id":turn_id,
            "turn_id":turn_id,"actor":"human","projection":{"content":"Committed after subscribe"}
        });
        if owner == 1 {
            storage
                .command(operation, payload.as_object(), Some(turn_id), None)
                .unwrap();
        } else {
            let config = connection.with_file_name("foreign-sync-storage.json");
            std::fs::write(&config, foreign.to_string()).unwrap();
            let foreign_storage =
                tofu_front_host::storage_auth::open_storage_client(&config, owner).unwrap();
            foreign_storage
                .command(operation, payload.as_object(), Some(turn_id), None)
                .unwrap();
        }
    }
    loop {
        line.clear();
        assert_ne!(
            stream.read_line(&mut line).unwrap(),
            0,
            "SSE response closed before replay"
        );
        if let Some(payload) = line.strip_prefix("data: ") {
            let event: Value = serde_json::from_str(payload).unwrap();
            assert!(!payload.contains("foreign-sync"), "{event}");
            assert_ne!(event["type"], "sync.reset_required", "{event}");
            if event["type"] == "turn.upsert" {
                assert_eq!(
                    event["payload"]["turns"][0]["turnId"],
                    "owned-sync-after-open"
                );
                assert_eq!(event["syncSeq"], sequence + 1);
                break;
            }
        }
    }
}
