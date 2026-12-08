//! Read bounded, revision-fenced conversation diagnostics through the real HTTP host.

use super::knowledge_batch_upload::json_response;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const OWNER_TOKEN: &str = "tofu_live_diagnostic_fixture_owner";
const TENANT_TOKEN: &str = "tofu_live_diagnostic_fixture_tenant";
const CONVERSATION: &str = "bounded-diagnostic-conversation";
const FOREIGN: &str = "bounded-diagnostic-other-conversation";
const EMPTY: &str = "bounded-diagnostic-empty-conversation";
const TURN: &str = "bounded-diagnostic-turn";
const CONTENT: &str = "The stored diagnostics show this revision’s text.";

#[test]
fn sqlite_owned_bounded_conversation_diagnostic() {
    let root = scratch("sqlite-bounded-conversation-diagnostic");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let seed =
        |operation: &str, payload: Value, command: &str| sidecar.seed(operation, payload, command);
    seed_owner(seed);
    seed(
        "conversation.create",
        json!({"conv_id":FOREIGN,"user_id":2,"title":"Foreign private title"}),
        FOREIGN,
    );
    seed_credential(
        seed,
        "diagnostic-named-tenant",
        TENANT_TOKEN,
        "fixture-tenant",
    );
    assert_eq!(
        sidecar.query_fixture(
            "conversation.diagnostic",
            json!({
                "conv_id":CONVERSATION,"user_id":1,"kind":"header",
            })
        )["totalCount"],
        1
    );
    let server = start_server_at_connection(
        root.clone(),
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
               "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
        |_, command| {
            command.env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    verify(&server);
    let path = format!("/api/v4/conversations/{CONVERSATION}/diagnostic");
    json_response(
        &request_with_token(server.address, "GET", &path, Some(TENANT_TOKEN)),
        403,
    );

    let client = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let rejected_scopes = [
        json!({"conv_id":FOREIGN,"user_id":2,"kind":"header"}),
        json!({"conv_id":CONVERSATION,"user_id":1,"kind":"header","tenant_id":"fixture-tenant"}),
    ];
    for payload in rejected_scopes {
        let denied = client
            .query("conversation.diagnostic", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(denied.code, "database_forbidden");
    }
    for scope in [json!({"user_id": 2}), json!({"tenant_id":"fixture-tenant"})] {
        let mut payload =
            json!({"conv_id": CONVERSATION, "user_id":1, "updates":{"title":"forged"}});
        payload
            .as_object_mut()
            .unwrap()
            .extend(scope.as_object().unwrap().clone());
        let denied = client
            .command(
                "conversation.metadata.update",
                payload.as_object(),
                Some("diagnostic-refuse-title"),
                None,
            )
            .unwrap_err();
        assert_eq!(denied.code, "database_forbidden");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_owned_bounded_conversation_diagnostic() {
    let root = scratch("tofudb-bounded-conversation-diagnostic");
    let connect = |daemon: &RunningServer, owner| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            daemon.address.port(),
            TOKEN.as_bytes(),
            owner,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    };
    {
        let foreign = start_native_authority_for_owner(&root, 2, false);
        let client = connect(&foreign, 2);
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id":FOREIGN,"user_id":2,"title":"Foreign private title",
                })
                .as_object(),
                Some(FOREIGN),
                None,
            )
            .unwrap();
    }
    let daemon = serve_native_authority_for_owner(&root, 1, false);
    let client = connect(&daemon, 1);
    seed_owner(|op, payload, command| {
        client
            .command(op, payload.as_object(), Some(command), None)
            .unwrap()
    });
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":daemon.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1}),
        |_, command| {
            command.env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    verify(&server);
}

fn seed_owner(mut seed: impl FnMut(&str, Value, &str) -> Value) {
    seed_credential(&mut seed, "diagnostic-owner", OWNER_TOKEN, "");
    seed(
        "conversation.create",
        json!({"conv_id":CONVERSATION,"user_id":1,"title":"Bounded diagnostic fixture"}),
        CONVERSATION,
    );
    seed(
        "conversation.create",
        json!({"conv_id":EMPTY,"user_id":1,"title":"Empty title fixture"}),
        EMPTY,
    );
    let appended = seed(
        "turn.append_settled",
        json!({
            "conversation_id":CONVERSATION,"user_id":1,"command_id":TURN,"turn_id":TURN,"actor":"human",
            "projection":{"content":CONTENT},
        }),
        TURN,
    );
    assert_eq!(appended["turn"]["turnId"], TURN);
}

fn seed_credential(
    mut seed: impl FnMut(&str, Value, &str) -> Value,
    id: &str,
    token: &str,
    tenant: &str,
) {
    seed(
        "credential.create",
        json!({
            "credential_id":id,"owner_user_id":1,"tenant_id":tenant,"name":id,"prefix":"tofu_live_",
            "secret_hash":format!("{:x}", Sha256::digest(token)),"scopes":["conversations"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        id,
    );
}

fn verify(server: &RunningServer) {
    let path = format!("/api/v4/conversations/{CONVERSATION}/diagnostic");
    let get = |path: &str| request_with_token(server.address, "GET", path, Some(OWNER_TOKEN));
    json_response(&request_with_token(server.address, "GET", &path, None), 401);
    let header = json_response(&get(&path), 200);
    let metadata = &header["data"]["document"]["metadata"];
    assert_eq!(metadata["id"], CONVERSATION);
    assert_eq!(metadata["title"], "Bounded diagnostic fixture");
    assert_eq!(header["data"]["totalCount"], 1);
    assert_eq!(header["data"]["turnNative"], true);
    assert!(!header.to_string().contains(CONTENT));
    let revision = header["data"]["revision"].as_u64().unwrap();

    let head = request_with_token(server.address, "HEAD", &path, Some(OWNER_TOKEN));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");

    let turn_path = format!("{path}?kind=turn&revision={revision}&index=0");
    let turn = json_response(&get(&turn_path), 200);
    assert_eq!(turn["data"]["turn"]["turnId"], TURN);
    let format = turn["data"]["source"]["format"].as_str().unwrap();
    assert!(matches!(format, "projection" | "turn"));
    assert!(!turn.to_string().contains(CONTENT));
    let source = turn["data"]["source"]["token"].as_str().unwrap();
    let total_bytes = turn["data"]["source"]["totalBytes"].as_u64().unwrap();

    let chunk_path = format!("{path}?kind=chunk&revision={revision}&index=0&source_token={source}");
    let mut content = Vec::new();
    let mut offset = 0;
    loop {
        let chunk = json_response(&get(&format!("{chunk_path}&offset={offset}&limit=17")), 200);
        assert_eq!(chunk["data"]["sourceToken"], source);
        assert_eq!(chunk["data"]["offset"], offset);
        assert_eq!(chunk["data"]["totalBytes"], total_bytes);
        let bytes = STANDARD
            .decode(chunk["data"]["data"].as_str().unwrap())
            .unwrap();
        assert!(!bytes.is_empty() && bytes.len() <= 17);
        content.extend(bytes);
        let Some(next) = chunk["data"]["nextOffset"].as_u64() else {
            break;
        };
        assert_eq!(next, content.len() as u64);
        offset = next;
    }
    assert_eq!(content.len() as u64, total_bytes);
    let mut projection: Value = serde_json::from_slice(&content).unwrap();
    if format == "turn" {
        projection = projection["projection"].take();
    }
    assert_eq!(projection["content"], CONTENT);

    let stale_path = format!("{path}?kind=turn&index=0&revision={}", revision + 1);
    json_response(&get(&stale_path), 409);
    let stale_source = format!(
        "{path}?kind=chunk&revision={revision}&index=0&offset=0&source_token={}",
        "0".repeat(64)
    );
    json_response(&get(&stale_source), 409);
    let foreign_path = format!("/api/v4/conversations/{FOREIGN}/diagnostic");
    let foreign = get(&foreign_path);
    assert_eq!(
        json_response(&foreign, 404)["code"],
        "diagnostic_conversation_not_found"
    );
    assert!(!foreign.contains("Foreign private title"));

    let generate = |conversation, body, status| {
        json_response(
            &request_with_body(
                server.address,
                "POST",
                &format!("/api/v4/conversations/{conversation}/generate-title"),
                Some(OWNER_TOKEN),
                body,
            ),
            status,
        )
    };
    let title = generate(CONVERSATION, r#"{"lang":"en"}"#, 200);
    assert_eq!(title["data"]["title"], CONTENT);
    let header = json_response(&get(&path), 200);
    assert_eq!(header["data"]["document"]["metadata"]["title"], CONTENT);
    generate(CONVERSATION, r#"{"title":"injected title"}"#, 400);
    generate(EMPTY, "{}", 400);
    generate(FOREIGN, "{}", 404);

    let patch_settings = |conversation, body, status| {
        json_response(
            &request_with_body(
                server.address,
                "PATCH",
                &format!("/api/v4/conversations/{conversation}/settings"),
                Some(OWNER_TOKEN),
                body,
            ),
            status,
        )
    };
    let read_conversation =
        || json_response(&get(&format!("/api/v4/conversations/{CONVERSATION}")), 200);
    let previous_update = read_conversation()["data"]["updatedAt"].clone();
    assert!(previous_update.is_number());
    patch_settings(CONVERSATION, r#"{"temperature":0.7}"#, 200);
    patch_settings(CONVERSATION, r#"{"schedulerEnabled":false}"#, 200);
    patch_settings(CONVERSATION, r#"{"touchUpdatedAt":true}"#, 400);
    patch_settings(FOREIGN, r#"{"temperature":0.1}"#, 404);
    let document = read_conversation();
    let conversation = &document["data"];
    assert_eq!(conversation["settings"]["temperature"], 0.7);
    assert_eq!(conversation["settings"]["schedulerEnabled"], false);
    assert_eq!(conversation["updatedAt"], previous_update);

    json_response(
        &request_with_body(
            server.address,
            "PATCH",
            &format!("/api/v4/conversations/{CONVERSATION}/settings/resolve"),
            Some(OWNER_TOKEN),
            r#"{"conv_settings":{"model":"fixture-model"},"overrides":{"model":"other-model"}}"#,
        ),
        200,
    );
    assert_eq!(
        read_conversation()["data"]["settings"]["model"],
        "fixture-model"
    );
}
