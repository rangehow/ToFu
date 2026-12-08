//! Billing account reads through public HTTP and the durable authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const OWNER: u64 = 2;
const ACCOUNT: &str = "billing-fixture-owner";
const OTHER: &str = "billing-fixture-other";
const SELF_TOKEN: &str = "tofu_live_billing_fixture_self";
const ADMIN_TOKEN: &str = "tofu_live_billing_fixture_admin";
const NO_ACCOUNT_TOKEN: &str = "tofu_live_billing_fixture_no_account";

#[test]
fn sqlite_billing_reads_keep_account_and_admin_scope() {
    let root = scratch("sqlite-native-billing-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(|op, body, id| sidecar.seed(op, body, id));
    let connection = json!({
        "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
        "port":sidecar.authority.port,"token":TOKEN,"ownerId":OWNER,
    });
    verify(root.clone(), connection);
    verify_sqlite_scope(&root.join("storage-connection.json"));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_billing_reads_keep_account_and_admin_scope() {
    let root = scratch("tofudb-native-billing-reads");
    let daemon = start_native_authority_for_owner(&root, OWNER, false);
    let port = daemon.address.port();
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        port,
        TOKEN.as_bytes(),
        OWNER,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed(|op, body, id| {
        client
            .command(op, body.as_object(), Some(id), None)
            .unwrap()
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":OWNER,"tenantId":1}),
    );
}

fn verify_sqlite_scope(connection: &Path) {
    use tofu_db::account_read::{
        BILLING_SCOPE_FIELD as SCOPE_FIELD, LEDGER_LIST, PAYMENT_LIST, REDEEM_CODE_LIST, WALLET_GET,
    };
    let client = tofu_front_host::storage_auth::open_storage_client(connection, OWNER).unwrap();
    let mut foreign = json!({
        "user_id":OTHER,"provider":"","status":"","limit":1,"offset":0,
        (SCOPE_FIELD):{"owner_user_id":OWNER,"access":"own_account"},
    });
    let query = |operation, payload: &Value| {
        client
            .query(operation, payload.as_object(), None, None)
            .unwrap_err()
            .code
    };
    let wallet = json!({
        "user_id":OTHER,
        (SCOPE_FIELD):{"owner_user_id":OWNER,"access":"own_account"},
    });
    assert_eq!(query(WALLET_GET, &wallet), "database_forbidden");
    let mut ledger = wallet;
    ledger["limit"] = json!(1);
    ledger["offset"] = json!(0);
    ledger["kinds"] = json!(["topup"]);
    assert_eq!(query(LEDGER_LIST, &ledger), "database_forbidden");
    ledger["user_id"] = json!(ACCOUNT);
    ledger[SCOPE_FIELD]["owner_user_id"] = json!(OWNER + 1);
    assert_eq!(query(LEDGER_LIST, &ledger), "database_forbidden");
    ledger[SCOPE_FIELD]["owner_user_id"] = json!(OWNER);
    ledger["unexpected"] = json!(true);
    assert_eq!(query(LEDGER_LIST, &ledger), "database_forbidden");
    assert_eq!(query(PAYMENT_LIST, &foreign), "database_forbidden");
    foreign[SCOPE_FIELD]["owner_user_id"] = json!(OWNER + 1);
    assert_eq!(query(PAYMENT_LIST, &foreign), "database_forbidden");
    foreign.as_object_mut().unwrap().remove(SCOPE_FIELD);
    assert_eq!(query(PAYMENT_LIST, &foreign), "database_forbidden");
    assert_eq!(
        query(
            REDEEM_CODE_LIST,
            &json!({
                "batch":"","status":"all","limit":1,"offset":0,
                (SCOPE_FIELD):{"owner_user_id":OWNER,"access":"own_account"},
            })
        ),
        "database_forbidden"
    );
}

fn seed(command: impl Fn(&str, Value, &str) -> Value) {
    for (account, owner) in [(ACCOUNT, OWNER), (OTHER, OWNER + 1)] {
        let row = command(
            "tenant.user.create",
            json!({
                "user_id":account,"email":format!("{account}@example.test"),
                "password_hash":"local-fixture","display_name":account,"role":"user","created_at":100,
            }),
            account,
        );
        assert_eq!(row["owner_user_id"], owner);
    }
    for (account, amount) in [(ACCOUNT, 12_000), (OTHER, 34_000)] {
        let ledger_id = format!("{account}-deposit");
        command(
            "billing.wallet.apply",
            json!({
                "user_id":account,"kind":"topup","amount_micro":amount,"ref_type":"deposit",
                "ref_id":ledger_id,"ledger_id":ledger_id,
            }),
            &ledger_id,
        );
    }
    for (id, token, account, scope) in [
        ("billing-self", SELF_TOKEN, ACCOUNT, "conversations"),
        ("billing-admin", ADMIN_TOKEN, ACCOUNT, "admin"),
        ("billing-unbound", NO_ACCOUNT_TOKEN, "", "conversations"),
    ] {
        command(
            "credential.create",
            json!({
                "owner_user_id":OWNER,"credential_id":id,"account_user_id":account,
                "tenant_id":"","name":id,"prefix":"tofu_live_","scopes":[scope],
                "secret_hash":format!("{:x}", Sha256::digest(token)),
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            id,
        );
    }
    for (id, account, status) in [
        ("pay-owner-a", ACCOUNT, "pending"),
        ("pay-owner-b", ACCOUNT, "pending"),
        ("pay-other", OTHER, "pending"),
        ("pay-owner-failed", ACCOUNT, "failed"),
    ] {
        let record = command(
            "billing.payment.record",
            json!({
                "id":id,"user_id":account,"provider":"stripe","provider_id":format!("fixture-{id}"),
                "amount_minor":500,"currency":"USD","credit_micro":10_000,
                "status":status,"raw":{"item":"local fixture only"},
            }),
            id,
        );
        assert_eq!(record["created"], true);
    }
    for (batch, codes) in [
        ("batch-a", ["fixture-code-a", "fixture-code-b"]),
        ("batch-b", ["fixture-code-y", "fixture-code-z"]),
    ] {
        let result = command(
            "billing.redeem_codes.mint",
            json!({
                "codes":codes,"amount_micro":10_000,"batch":batch,"created_by":ACCOUNT,
                "created_at":100,"expires_at":0,"note":"local fixture only",
            }),
            batch,
        );
        assert_eq!(result["created"], 2);
    }
}

fn verify(root: PathBuf, connection: Value) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", OWNER.to_string());
    });
    let get =
        |path: &str, token: &str| request_with_token(server.address, "GET", path, Some(token));
    let wallet = get("/api/v4/billing/wallet", SELF_TOKEN);
    let ledger = get("/api/v4/billing/ledger?kinds=topup", SELF_TOKEN);
    assert!(
        wallet.starts_with("HTTP/1.1 200 ") && ledger.starts_with("HTTP/1.1 200 "),
        "wallet: {wallet}\nledger: {ledger}"
    );
    let wallet = json_response(&wallet, 200);
    assert_eq!(wallet["data"]["user_id"], ACCOUNT);
    assert_eq!(wallet["data"]["balance_micro"], 12_000);
    let ledger = json_response(&ledger, 200);
    assert_eq!(ledger["data"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        ledger["data"]["entries"][0]["id"],
        format!("{ACCOUNT}-deposit")
    );
    assert_eq!(ledger["data"]["entries"][0]["amount_micro"], 12_000);
    for route in ["/api/v4/billing/wallet", "/api/v4/billing/ledger"] {
        let foreign = format!("{route}?user_id={OTHER}");
        json_response(&get(&foreign, SELF_TOKEN), 403);
        let own = json_response(&get(&foreign, ADMIN_TOKEN), 200);
        let amount = if route.ends_with("wallet") {
            &own["data"]["balance_micro"]
        } else {
            &own["data"]["entries"][0]["amount_micro"]
        };
        assert_eq!(*amount, 34_000, "{route} {own}");
    }
    let first = json_response(
        &get(
            "/api/v4/billing/payments?status=pending&limit=1",
            SELF_TOKEN,
        ),
        200,
    );
    assert_eq!(first["data"]["payments"][0]["id"], "pay-owner-b");
    let second = json_response(
        &get(
            "/api/v4/billing/payments?status=pending&limit=1&offset=1",
            SELF_TOKEN,
        ),
        200,
    );
    assert_eq!(second["data"]["payments"][0]["id"], "pay-owner-a");
    assert_eq!(second["data"]["offset"], 1);
    let third = json_response(
        &get(
            "/api/v4/billing/payments?status=pending&limit=1&offset=2",
            SELF_TOKEN,
        ),
        200,
    );
    assert_eq!(third["data"]["payments"], json!([]));

    let target = format!("/api/v4/billing/payments?user_id={OTHER}");
    json_response(&get(&target, SELF_TOKEN), 403);
    let foreign = json_response(&get(&target, ADMIN_TOKEN), 200);
    assert_eq!(foreign["data"]["payments"].as_array().unwrap().len(), 1);
    assert_eq!(foreign["data"]["payments"][0]["id"], "pay-other");
    json_response(&get("/api/v4/billing/payments", NO_ACCOUNT_TOKEN), 403);

    let codes = "/api/v4/billing/redeem-codes?batch=batch-a&status=unredeemed&limit=1&offset=1";
    json_response(&get(codes, SELF_TOKEN), 403);
    let codes = json_response(&get(codes, ADMIN_TOKEN), 200);
    assert_eq!(codes["data"]["codes"].as_array().unwrap().len(), 1);
    assert_eq!(codes["data"]["codes"][0]["code"], "fixture-code-b");
    assert_eq!(codes["data"]["codes"][0]["batch"], "batch-a");
    assert_eq!(codes["data"]["offset"], 1);
}
