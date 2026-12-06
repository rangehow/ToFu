//! Signed Settings requests rotate the current owned companion credit link.

use super::{knowledge_batch_upload::json_response, *};
use sha2::{Digest, Sha256};

const ACTIONS: &str = "/api/v4/oauth/accounts/commands";
const INVENTORY: &str = "/api/v4/oauth/accounts?provider=codex";
const ADMIN: &str = "tofu_live_credit_rotation_admin_fixture";
const ACCOUNT: &str = "oa_ae5328e9a59e921e664c9ac69d1fa663";
const OLD_REFERENCE: &str = "mrs_credit_rotation_prior_fixture";
const NEW_KEY: &str = "credit-rotation-new-synthetic-only";
const BASE: &str = "https://api.openai.com/v1";
const WIRE: &str = "credit-rotation-fixture-wire";

#[test]
fn sqlite_subscription_credit_rotation() {
    let root = scratch("sqlite-subscription-credit-rotation");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed("", |operation, payload, id| {
        sidecar.seed(operation, payload, id)
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"}),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_subscription_credit_rotation() {
    let root = scratch("tofudb-subscription-credit-rotation");
    let authority = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    seed("1", |operation, payload, id| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap()
    });
    verify(root, connection);
}

fn seed(tenant: &str, command: impl Fn(&str, Value, &str) -> Value) {
    command(
        "credential.create",
        json!({
            "credential_id":"credit-rotation-admin","owner_user_id":1,"tenant_id":tenant,
            "name":"credit-rotation-admin","prefix":"tofu_live_",
            "secret_hash":format!("{:x}", Sha256::digest(ADMIN)),
            "scopes":["admin"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1.0,
        }),
        "credit-rotation-admin",
    );
    assert_eq!(
        command(
            "model_routing.secret.put",
            json!({
                "owner_user_id":1,"tenant_id":tenant,"secret_reference":OLD_REFERENCE,
                "ciphertext":"prior-opaque-credit-fixture","updated_at":1.0,
            }),
            "credit-rotation-old-secret"
        )["secret_reference"],
        OLD_REFERENCE
    );
    let model = json!({"creator_id":"openai","model_id":"credit-rotation-fixture"});
    assert_eq!(
        command(
            "model_routing.commit",
            json!({
                "owner_user_id":1,"tenant_id":tenant,"expected_revision":0,"updated_at":1.0,
                "document":{
                    "contract_version":"tofu.model-routing/v2","revision":1,
                    "creators":[{"creator_id":"openai","name":"OpenAI"}],
                    "models":[{"creator_id":"openai","model_id":"credit-rotation-fixture","display_name":"Fixture",
                        "capabilities":["text"], "context_window":8192}],
                    "providers":[{"provider_id":"sub_credit_codex","name":"Codex credits","scope":"owner","brand":"openai"}],
                    "provider_accesses":[{"provider_access_id":"credit-access","provider_id":"sub_credit_codex","enabled":true,"quota_policy":{}}],
                    "connections":[{"connection_id":"credit-connection","provider_access_id":"credit-access","base_url":BASE,
                        "protocol":"openai","priority":1,"enabled":true}],
                    "credentials":[{"credential_id":"credit-credential","provider_access_id":"credit-access","kind":"api_key",
                        "enabled":true,"secret_reference":OLD_REFERENCE,"key_hint":"old-fixture",
                        "authorization":{"connection_ids":["credit-connection"],"models":[model]},"quota_policy":{}}],
                    "offerings":[{"offering_id":"credit-offering","provider_access_id":"credit-access","identity_state":"confirmed",
                        "model":model,"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":100}],
                    "deployments":[{"deployment_id":"credit-deployment","offering_id":"credit-offering","connection_id":"credit-connection",
                        "wire_model_id":WIRE,"priority":1,"max_output_tokens":256,"identity_confidence":"high","probe_status":"passed"}],
                    "subscription_accounts":[{"provider":"codex","account_id":ACCOUNT,"method":"api_credit","credential_id":"credit-credential",
                        "subject_fingerprint":"b".repeat(64),"alias":"Keep alias","is_default":true,"secret_reference":"","expires_at":0}],
                    "revocation_history":[],
                },
            }),
            "credit-rotation-link"
        )["revision"],
        1
    );
}

fn verify(root: PathBuf, connection: Value) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    let read = || {
        json_response(
            &request_with_token(server.address, "GET", INVENTORY, Some(ADMIN)),
            200,
        )["data"]
            .clone()
    };
    let initial = read();
    assert_eq!(initial["revision"], 1);
    let credit = initial["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account_id"] == ACCOUNT)
        .unwrap();
    assert_eq!(credit["status"], "authorized");
    let body = json!({"action":"reauth","provider":"codex","method":"api_credit","account_id":ACCOUNT,
        "api_key":NEW_KEY,"expected_revision":1});
    let response = request_with_body(
        server.address,
        "POST",
        ACTIONS,
        Some(ADMIN),
        &body.to_string(),
    );
    assert!(!response.contains(NEW_KEY));
    assert_eq!(json_response(&response, 200)["data"]["revision"], 2);
}
