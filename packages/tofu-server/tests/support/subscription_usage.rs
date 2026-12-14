//! The subscription page reads real persisted usage on both native authorities.

use super::knowledge_batch_upload::json_response;
use super::*;

#[test]
fn sqlite_subscription_usage_deduplicates_owned_receipts() {
    let root = scratch("sqlite-subscription-usage");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_receipts(|op, body, receipt| sidecar.seed(op, body, receipt));
    sidecar.seed(
        "conversation.create",
        json!({"conv_id":"subscription-foreign","user_id":2}),
        "create-foreign-subscription",
    );
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let client = super::swarm_dispatch::connect_authority(&root, &connection);
    assert_subscription_usage(root, connection);
    for (owner, tenant) in [(2, ""), (1, "foreign-tenant")] {
        let payload = json!({
            "user_id":owner,"tenant_id":tenant,"conv_id":"subscription-first",
            "timestamp_gte":0,"timestamp_lt":2000,
        });
        let error = client
            .query("conversation.turn_usage", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{error}");
    }
    let seen = sidecar.authority.seen.lock().unwrap();
    let reads: Vec<_> = seen
        .iter()
        .filter(|(operation, _)| operation == "conversation.turn_usage")
        .collect();
    // Exact-invalidation caching for rev==0 conversations in oauth_accounts/usage
    // serves the two conversations once across both HTTP reads (2 RPCs vs 4).
    assert_eq!(reads.len(), 2);
    assert!(reads.iter().all(|(_, payload)| payload["user_id"] == 1));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db through TOFUDB_CERTIFICATION_BIN"]
fn tofudb_subscription_usage_deduplicates_owned_receipts() {
    let root = scratch("tofudb-subscription-usage");
    let native = start_native_authority(&root, false);
    let (connection, client) = super::swarm_dispatch::connect(&root, &native);
    seed_receipts(|op, body, receipt| {
        client
            .command(op, body.as_object(), Some(receipt), None)
            .unwrap()
    });
    assert_subscription_usage(root, connection);
}

fn seed_receipts(seed: impl Fn(&str, Value, &str) -> Value) {
    seed(
        "model_routing.commit",
        json!({
            "owner_user_id":1,"tenant_id":"","expected_revision":0,"updated_at":1,
            "document":{"contract_version":"tofu.model-routing/v2","revision":1,
                "subscription_accounts":[{"provider":"antigravity","method":"local_cli",
                    "account_id":"oa_fixture","subject_fingerprint":"a".repeat(64),
                    "expires_at":1000,"is_default":true}]
            }
        }),
        "subscription-account-fixture",
    );
    for id in ["subscription-first", "subscription-second"] {
        seed(
            "conversation.create",
            json!({"conv_id":id,"user_id":1}),
            &format!("create-{id}"),
        );
        seed(
            "turn.append_settled",
            json!({
                "conversation_id":id,"user_id":1,"actor":"assistant","kind":"reply",
                "command_id":id,"status":"completed","created_at":1000,
                "projection":{"content":"Saved local usage.", "timestamp":1000, "apiRounds":[{
                    "providerId":"oauth_codex","subscriptionProvider":"codex",
                    "usageReceiptId":"shared-subscription-receipt",
                    "usage":{"input_tokens":10,"output_tokens":7},"cost":{"costUsd":0.125},
                    "requestTimestampMs":1000
                },{
                    "providerId":"antigravity","subscriptionProvider":"antigravity","accountId":"oa_fixture",
                    "usageReceiptId":"shared-account-receipt",
                    "usage":{"input_tokens":2,"output_tokens":1},"requestTimestampMs":1000
                }]},
                "settlement":{"outcome":"completed","cause":"fixture","resumeOptions":[]}
            }),
            &format!("settle-{id}"),
        );
    }
}

fn assert_subscription_usage(root: PathBuf, connection: Value) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let reply = json_response(&get(server.address, "/api/v4/oauth/usage"), 200);
    let data = &reply["data"];
    assert_eq!(data["source"], "local_record", "{data}");
    assert_eq!(data["conversationsScanned"], 2, "{data}");
    assert_eq!(data["providers"]["codex"]["requests"], 1, "{data}");
    assert_eq!(data["providers"]["codex"]["tokens"], 17, "{data}");
    assert_eq!(data["providers"]["codex"]["costUsd"], 0.125, "{data}");
    let reply = json_response(
        &get(
            server.address,
            "/api/v4/oauth/accounts?provider=antigravity",
        ),
        200,
    );
    let inventory = &reply["data"];
    assert_eq!(inventory["revision"], 1, "{inventory}");
    let account = &inventory["usage"]["accounts"]["oa_fixture"];
    assert_eq!(account["requests"], 1, "{inventory}");
    assert_eq!(account["tokens"], 3, "{inventory}");
}
