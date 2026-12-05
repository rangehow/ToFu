//! Public conversation search backed by the actual asynchronous Turn indexes.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const SEARCH: &str = "/api/v4/conversations/search";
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
    seed(
        &root,
        &foreign,
        2,
        "foreign-transcript",
        "saffrontrail and foreignonly appear here",
    );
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
    let server = start_server_at_connection(root, connection, |_, _| {});
    verify_hit(server.address, None, "owned-transcript", true);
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
