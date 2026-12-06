//! Real HTTP receipts and durable frontend log lines on both authority transports.
use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};

const RELAY: &str = "/api/v4/logs/client";
const TOKEN_ID: &str = "frontend-log-chat";
const CHAT_TOKEN: &str = "tofu_live_frontend_log_chat_fixture";

#[test]
fn sqlite_client_relay_persists_sanitized_browser_logs() {
    let root = scratch("sqlite-client-log-relay");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("credential.create", chat_credential(""), TOKEN_ID);
    verify(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_client_relay_persists_sanitized_browser_logs() {
    let root = scratch("tofudb-client-log-relay");
    let daemon = start_native_authority_for_owner(&root, 1, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &daemon);
    client
        .command(
            "credential.create",
            chat_credential("1").as_object(),
            Some(TOKEN_ID),
            None,
        )
        .unwrap();
    verify(root, connection);
}

fn chat_credential(tenant: &str) -> Value {
    json!({
        "credential_id":TOKEN_ID,"owner_user_id":1,"tenant_id":tenant,
        "name":TOKEN_ID,"prefix":"tofu_live_","secret_hash":format!("{:x}",Sha256::digest(CHAT_TOKEN)),
        "scopes":["chat"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
    })
}

fn verify(root: PathBuf, connection: Value) {
    let path = root.join("logs/frontend.log");
    let start = || {
        start_server_at_connection(root.clone(), connection.clone(), |_, command| {
            command
                .env("TOFU_AUTH_MODE", "multi-user")
                .env("TOFU_CLIENT_LOG_RELAY", "1");
        })
    };
    let server = start();
    let write = |server: &RunningServer, body: &Value, status| {
        json_response(
            &request_with_body(
                server.address,
                "POST",
                RELAY,
                Some(CHAT_TOKEN),
                &body.to_string(),
            ),
            status,
        )
    };
    let payload = json!({
        "session":"relay\r\nfixture","url":"https://fixture.invalid/?private=url-only-fixture",
        "entries":[{
            "lv":"warn",
            "msg":"Synthetic browser line\r\ncontinued\u{2028}here. Authorization: Bearer test-only-credential-12345678",
            "n":2,
        }],
    });
    json_response(
        &request_with_body(server.address, "POST", RELAY, None, &payload.to_string()),
        401,
    );
    assert!(!path.exists());
    let accepted = write(&server, &payload, 200);
    assert_eq!(accepted["data"], json!({"relayed":1,"dropped":0}));
    let saved = std::fs::read_to_string(&path).unwrap();
    assert_eq!(saved.lines().count(), 1);
    assert!(saved.contains("[WARNING] frontend"));
    assert!(saved.contains("[client:relay  fixture]"));
    assert!(saved.contains("continued ⏎ here."));
    assert!(saved.contains("Authorization: [redacted]"));
    assert!(saved.contains("(×2)"));
    assert!(!saved.contains("test-only-credential"));
    assert!(!saved.contains("url-only-fixture"));

    let entries: Vec<_> = (0..201)
        .map(|index| json!({"lv":"info","msg":format!("browser-burst-{index:03}")}))
        .collect();
    let burst = write(&server, &json!({"entries":entries}), 200);
    assert_eq!(burst["data"], json!({"relayed":200,"dropped":1}));
    let full = std::fs::read_to_string(&path).unwrap();
    assert!(full.starts_with(&saved));
    assert_eq!(full.lines().count(), 202);
    assert!(!full.contains("browser-burst-000"));
    assert!(full.contains("browser-burst-001"));
    assert!(full.contains("browser-burst-200"));

    drop(server);
    let server = start();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    let prior = path.with_extension("kept");
    std::fs::rename(&path, &prior).unwrap();
    std::fs::create_dir(&path).unwrap();
    let failed = write(&server, &payload, 503);
    assert_eq!(failed["code"], "client_log_storage_unavailable");
    assert_eq!(std::fs::read_to_string(&prior).unwrap(), full);
}
