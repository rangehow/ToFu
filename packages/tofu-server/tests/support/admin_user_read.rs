//! Administrator user details over the HTTP entry point and durable stores.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_db::account_patch::ADMIN_USER_PATCH;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageBackend, StorageV2Client};

const OWNER: u64 = 2;
const ACCOUNT: &str = "admin-user-fixture-owner";
const NEIGHBOR: &str = "admin-user-fixture-neighbor";
const ADMIN_TOKEN: &str = "tofu_live_admin_user_fixture_admin";
const USER_TOKEN: &str = "tofu_live_admin_user_fixture_member";
const NAMED_TENANT_ADMIN: &str = "tofu_live_admin_user_fixture_named_tenant";

/// The signed request proof binds the command identity and exact payload.
/// Count logical commands while checking any repeated delivery stays identical.
fn distinct_signed_dispatches<'a>(
    deliveries: impl Iterator<Item = &'a (String, Value)>,
    proof_field: &str,
) -> Vec<(&'a str, &'a Value)> {
    let mut signed = std::collections::BTreeMap::new();
    for (operation, payload) in deliveries {
        let proof = payload[proof_field]
            .as_str()
            .filter(|proof| proof.len() == 64 && proof.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .expect("signed admin storage dispatch");
        if let Some(prior) = signed.insert((operation.as_str(), proof), payload) {
            assert_eq!(
                prior, payload,
                "authorized replay must preserve its exact payload"
            );
        }
    }
    signed
        .into_iter()
        .map(|((operation, _), payload)| (operation, payload))
        .collect()
}

#[test]
fn sqlite_admin_user_detail_keeps_wallet_and_directory_scope() {
    let root = scratch("sqlite-admin-user-detail");
    let sidecar =
        manual_compaction_sql::Sidecar::start_losing_command_reply(&root, "credential.update");
    seed(|op, payload, id| sidecar.seed(op, payload, id));
    verify(
        root.clone(),
        json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":OWNER,
        }),
    );
    use tofu_db::account_patch::{
        ADMIN_USER_CREATE, ADMIN_USER_CREATE_PROOF_FIELD, ADMIN_USER_KEY_MINT,
        ADMIN_USER_KEY_MINT_PROOF_FIELD, ADMIN_USER_PATCH_PROOF_FIELD, OPERATOR_KEY_FIELD,
        OPERATOR_KEY_PROOF_FIELD,
    };
    {
        let dispatched = sidecar.authority.seen.lock().unwrap();
        assert!(!dispatched.iter().any(|(operation, _)| {
            matches!(
                operation.as_str(),
                "tenant.user.set_role" | "tenant.user.set_status"
            )
        }));
        let commands = distinct_signed_dispatches(
            dispatched
                .iter()
                .filter(|(operation, _)| operation == ADMIN_USER_PATCH),
            ADMIN_USER_PATCH_PROOF_FIELD,
        );
        assert!(commands.len() >= 3);
        let issued = distinct_signed_dispatches(
            dispatched.iter().filter(|(operation, payload)| {
                operation == ADMIN_USER_KEY_MINT
                    && payload.get(ADMIN_USER_KEY_MINT_PROOF_FIELD).is_some()
            }),
            ADMIN_USER_KEY_MINT_PROOF_FIELD,
        );
        assert_eq!(issued.len(), 1);
        let (_, receipt) = issued[0];
        assert_eq!(receipt["actor"]["owner_user_id"], OWNER);
        assert_eq!(receipt["user_id"], OWNER);
        assert_eq!(receipt["owner_user_id"], OWNER + 1);
        let delivered_keys = dispatched
            .iter()
            .filter(|(_, payload)| payload.get(OPERATOR_KEY_FIELD).is_some());
        let operator_keys =
            distinct_signed_dispatches(delivered_keys.clone(), OPERATOR_KEY_PROOF_FIELD);
        assert!(
            delivered_keys.count() > operator_keys.len(),
            "fixture should replay a dropped receipt"
        );
        assert_eq!(
            operator_keys
                .iter()
                .filter(|(op, _)| *op == "credential.create")
                .count(),
            2
        );
        // Three route updates and two explicitly rejected authority updates.
        assert_eq!(
            operator_keys
                .iter()
                .filter(|(op, _)| *op == "credential.update")
                .count(),
            5
        );
        assert!(operator_keys.iter().all(|(_, payload)| {
            payload["actor"]["owner_user_id"] == OWNER
                && payload[OPERATOR_KEY_FIELD]["owner_user_id"] == OWNER
        }));
        let account_creations = distinct_signed_dispatches(
            dispatched
                .iter()
                .filter(|(operation, _)| operation == ADMIN_USER_CREATE),
            ADMIN_USER_CREATE_PROOF_FIELD,
        );
        assert_eq!(account_creations.len(), 2);
        assert!(account_creations
            .iter()
            .all(|(_, payload)| payload["actor"]["owner_user_id"] == OWNER));
    }
    let client = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        OWNER,
    )
    .unwrap();
    let read = |account| {
        client.query(
            "tenant.user.get",
            json!({"user_id":account}).as_object(),
            None,
            None,
        )
    };
    assert_eq!(read(ACCOUNT).unwrap()["owner_user_id"], OWNER);
    assert_eq!(read(NEIGHBOR).unwrap_err().code, "database_forbidden");
    use tofu_db::account_read::{ADMIN_USER_LIST, ADMIN_USER_SCOPE_FIELD};
    for (scope_owner, access, requester) in [
        (OWNER, "own_account", OWNER),
        (OWNER + 1, "admin", OWNER),
        (OWNER, "admin", OWNER + 1),
    ] {
        let payload = json!({
            "user_id":requester,"limit":1,"offset":0,"status":"active",
            (ADMIN_USER_SCOPE_FIELD):{"owner_user_id":scope_owner,"access":access},
        });
        let denied = client
            .query(ADMIN_USER_LIST, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(denied.code, "database_forbidden");
    }
    for (owner, access) in [(OWNER, "own_account"), (OWNER + 1, "admin")] {
        let payload = json!({
            "user_id":NEIGHBOR,
            (ADMIN_USER_SCOPE_FIELD):{"owner_user_id":owner,"access":access},
        });
        let denied = client
            .query("tenant.user.get", payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(denied.code, "database_forbidden");
    }
    let credential = json!({
        "account_user_id":NEIGHBOR,"credential_id":"fixture-not-issued",
        "name":"Denied fixture key","prefix":"tofu_live_","secret_hash":format!("{:x}", Sha256::digest("not-issued")),
        "scopes":["conversations"],"rate_limit_rpm":60,"rate_limit_tpd":0,"created_at":100.0,
    });
    let mut issuance = json!({
        "user_id":OWNER,"owner_user_id":OWNER + 1,
        "actor":{"kind":"credential","owner_user_id":OWNER,"credential_id":"admin-user-fixture-member","tenant_id":""},
        "credential":credential,
    });
    let issue = |payload: &Value, command| {
        client.command(
            ADMIN_USER_KEY_MINT,
            payload.as_object(),
            Some(command),
            None,
        )
    };
    assert_eq!(
        issue(&issuance, "admin-key:ordinary-actor")
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    issuance["actor"]["credential_id"] = json!("admin-user-fixture-admin");
    issuance["owner_user_id"] = json!(OWNER);
    assert_eq!(
        issue(&issuance, "admin-key:incorrect-target-owner")
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    let mut generic = issuance["credential"].clone();
    generic["owner_user_id"] = json!(OWNER);
    assert_eq!(
        client
            .command(
                "credential.create",
                generic.as_object(),
                Some("admin-key:generic"),
                None
            )
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    let mut create = json!({
        "actor":{"kind":"credential","owner_user_id":OWNER,"credential_id":"admin-user-fixture-member","tenant_id":""},
        "user_id":"fixture-forbidden-account","email":"fixture-forbidden-account@example.test",
        "password_hash":"","display_name":"","role":"user","created_at":100,
    });
    let create_account = |payload: &Value, receipt| {
        client.command(ADMIN_USER_CREATE, payload.as_object(), Some(receipt), None)
    };
    assert_eq!(
        create_account(&create, "admin-create:member")
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    create["actor"]["owner_user_id"] = json!(OWNER + 1);
    assert_eq!(
        create_account(&create, "admin-create:other-owner")
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    assert!(sidecar
        .query_fixture(
            "tenant.user.get",
            json!({"user_id":"fixture-forbidden-account"})
        )
        .is_null());
}

#[test]
fn sqlite_admin_user_detail_keeps_open_bridge_policy() {
    let root = scratch("sqlite-open-bridge-key");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        |_, _| {},
    );
    let create = |scopes, metadata| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/keys",
            None,
            &json!({"name":"Open mode key fixture","scopes":scopes,"metadata":metadata})
                .to_string(),
        )
    };
    json_response(&create(["conversations"], json!({})), 403);
    json_response(&create(["agents:bridge"], json!({"other":"metadata"})), 403);
    let bridge = json_response(&create(["agents:bridge"], json!({})), 201);
    assert_eq!(bridge["data"]["key"]["owner_user_id"], 1);
    assert_eq!(bridge["data"]["key"]["scopes"], json!(["agents:bridge"]));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_admin_user_detail_keeps_directory_scope() {
    let root = scratch("tofudb-admin-user-detail");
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

fn seed(command: impl Fn(&str, Value, &str) -> Value) {
    for (account, owner) in [(ACCOUNT, OWNER), (NEIGHBOR, OWNER + 1)] {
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
    for (id, token, scope, tenant) in [
        ("admin-user-fixture-admin", ADMIN_TOKEN, "admin", ""),
        ("admin-user-fixture-member", USER_TOKEN, "conversations", ""),
        (
            "admin-user-fixture-named-tenant",
            NAMED_TENANT_ADMIN,
            "admin",
            "named-fixture-tenant",
        ),
    ] {
        command(
            "credential.create",
            json!({
                "owner_user_id":OWNER,"credential_id":id,"account_user_id":ACCOUNT,
                "tenant_id":tenant,"name":id,"prefix":"tofu_live_","scopes":[scope],
                "secret_hash":format!("{:x}", Sha256::digest(token)),
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
            }),
            id,
        );
    }
}

fn verify(root: PathBuf, connection: Value) {
    let target_connection = (connection["backend"] == "sqlite").then(|| {
        let mut target_connection = connection.clone();
        target_connection["ownerId"] = json!(OWNER + 1);
        target_connection
    });
    let mut config = ClientConfig::new(
        "127.0.0.1",
        u16::try_from(connection["port"].as_u64().unwrap()).unwrap(),
        TOKEN.as_bytes(),
        OWNER,
        connection["tenantId"].as_u64(),
    );
    if connection["backend"] == "sqlite" {
        config.backend = StorageBackend::Sqlite;
    }
    let client = StorageV2Client::new(config).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", OWNER.to_string());
    });
    let get = |path, token| request_with_token(server.address, "GET", path, token);
    let own = format!("/api/v4/users/{ACCOUNT}");
    let neighbor = format!("/api/v4/users/{NEIGHBOR}");
    let missing = "/api/v4/users/admin-user-fixture-missing";
    json_response(&get(&neighbor, None), 401);
    json_response(&get(&own, Some(USER_TOKEN)), 403);
    json_response(&get(&neighbor, Some(USER_TOKEN)), 403);
    json_response(&get(missing, Some(ADMIN_TOKEN)), 404);
    let own = json_response(&get(&own, Some(ADMIN_TOKEN)), 200);
    assert_eq!(own["data"]["id"], ACCOUNT);
    assert_eq!(own["data"]["owner_id"], OWNER);
    let other = json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200);
    assert_eq!(other["data"]["id"], NEIGHBOR);
    assert_eq!(other["data"]["owner_id"], OWNER + 1);
    assert!(other["data"].get("password_hash").is_none());
    let me = json_response(&get("/api/v4/users/me", Some(USER_TOKEN)), 200);
    assert_eq!(me["data"]["user"]["id"], ACCOUNT);

    let directory = "/api/v4/users?status=active&limit=1";
    json_response(&get(directory, None), 401);
    json_response(&get(directory, Some(USER_TOKEN)), 403);
    let first = json_response(&get(directory, Some(ADMIN_TOKEN)), 200);
    let second = json_response(
        &get(
            "/api/v4/users?status=active&limit=1&offset=1",
            Some(ADMIN_TOKEN),
        ),
        200,
    );
    assert_eq!(first["data"]["users"].as_array().unwrap().len(), 1);
    assert_eq!(second["data"]["users"].as_array().unwrap().len(), 1);
    let records = [&first["data"]["users"][0], &second["data"]["users"][0]];
    for (record, (account, owner)) in records
        .into_iter()
        .zip([(ACCOUNT, OWNER), (NEIGHBOR, OWNER + 1)])
    {
        assert_eq!(record["id"], account);
        assert_eq!(record["owner_id"], owner);
        assert!(record.get("password_hash").is_none());
    }
    assert_eq!(second["data"]["offset"], 1);
    let empty = json_response(
        &get("/api/v4/users?status=suspended", Some(ADMIN_TOKEN)),
        200,
    );
    assert_eq!(empty["data"]["users"], json!([]));

    let key_path = format!("{neighbor}/keys");
    let mint = |path, token| {
        request_with_body(
            server.address,
            "POST",
            path,
            token,
            r#"{"name":"Fixture conversations key","scopes":["conversations"]}"#,
        )
    };
    json_response(&mint(&key_path, None), 401);
    json_response(&mint(&key_path, Some(USER_TOKEN)), 403);
    let minted = json_response(&mint(&key_path, Some(ADMIN_TOKEN)), 201);
    let key = &minted["data"]["key"];
    assert_eq!(key["owner_user_id"], OWNER + 1);
    assert_eq!(key["account_user_id"], NEIGHBOR);
    assert_eq!(key["scopes"], json!(["conversations"]));
    assert!(key.get("secret_hash").is_none());
    let token = minted["data"]["token"].as_str().unwrap();
    assert!(token.starts_with("tofu_live_"));
    let target_server = target_connection.map(|connection| {
        json_response(&get("/api/v4/keys/whoami", Some(token)), 401);
        start_server_at_connection(
            scratch("sqlite-issued-key-owner"),
            connection,
            |_, command| {
                command
                    .env("TOFU_AUTH_MODE", "multi-user")
                    .env("TOFUDB_OWNER_ID", (OWNER + 1).to_string());
            },
        )
    });
    let target_address = target_server.as_ref().unwrap_or(&server).address;
    let identity = json_response(
        &request_with_token(target_address, "GET", "/api/v4/keys/whoami", Some(token)),
        200,
    );
    assert_eq!(identity["data"]["authenticated"], true);
    assert_eq!(identity["data"]["owner_id"], OWNER + 1);
    assert_eq!(identity["data"]["account_user_id"], NEIGHBOR);
    assert_eq!(identity["data"]["scopes"], json!(["conversations"]));
    json_response(&mint(&format!("{missing}/keys"), Some(ADMIN_TOKEN)), 404);

    let patch =
        |token, body| request_with_body(server.address, "PATCH", &neighbor, Some(token), body);
    let rejected = json_response(
        &patch(
            ADMIN_TOKEN,
            r#"{"role":"admin","status":"invalid-fixture-status"}"#,
        ),
        400,
    );
    assert_eq!(
        rejected["detail"],
        "Invalid status: 'invalid-fixture-status'"
    );
    assert_eq!(
        json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200)["data"],
        other["data"]
    );

    let valid = r#"{"role":"admin","status":"suspended"}"#;
    let denied = json_response(&patch(USER_TOKEN, valid), 403);
    assert_eq!(denied["detail"], "Missing required scope: admin");
    assert_eq!(
        json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200)["data"],
        other["data"]
    );

    let denied = json_response(&patch(NAMED_TENANT_ADMIN, valid), 403);
    assert_eq!(denied["code"], "permission_denied");
    assert_eq!(
        json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200)["data"],
        other["data"]
    );

    let patched = json_response(&patch(ADMIN_TOKEN, valid), 200);
    let stored = json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200);
    assert_eq!(patched["data"], stored["data"]);
    assert_eq!(stored["data"]["role"], "admin");
    assert_eq!(stored["data"]["status"], "suspended");

    verify_authority_receipts(&client);
    let final_account = json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200);
    assert_eq!(final_account["data"]["role"], "user");
    assert_eq!(final_account["data"]["status"], "active");

    let concurrent = |body| patch(ADMIN_TOKEN, body);
    let ready = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let ready = &ready;
        let role = scope.spawn(move || {
            ready.wait();
            concurrent(r#"{"role":"admin"}"#)
        });
        let status = scope.spawn(move || {
            ready.wait();
            concurrent(r#"{"status":"suspended"}"#)
        });
        json_response(&role.join().unwrap(), 200);
        json_response(&status.join().unwrap(), 200);
    });
    let final_account = json_response(&get(&neighbor, Some(ADMIN_TOKEN)), 200);
    assert_eq!(final_account["data"]["role"], "admin");
    assert_eq!(final_account["data"]["status"], "suspended");

    let create = |token| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/users",
            token,
            r#"{"email":"created-by-admin@example.test","display_name":"Created by fixture"}"#,
        )
    };
    json_response(&create(None), 401);
    json_response(&create(Some(USER_TOKEN)), 403);
    let created = json_response(&create(Some(ADMIN_TOKEN)), 201);
    let account = &created["data"]["user"];
    assert_eq!(account["email"], "created-by-admin@example.test");
    assert_eq!(account["display_name"], "Created by fixture");
    assert_eq!(account["role"], "user");
    assert_eq!(account["status"], "active");
    assert!(account.get("password_hash").is_none());
    let created_path = format!("/api/v4/users/{}", account["id"].as_str().unwrap());
    assert_eq!(
        json_response(&get(&created_path, Some(ADMIN_TOKEN)), 200)["data"],
        *account
    );
    let duplicate = json_response(&create(Some(ADMIN_TOKEN)), 400);
    assert_eq!(duplicate["detail"], "email already registered");

    let create_key = |token| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/keys",
            token,
            r#"{"name":"Operator fixture key","scopes":["conversations"],"metadata":{"source":"fixture"}}"#,
        )
    };
    json_response(&create_key(None), 401);
    json_response(&create_key(Some(USER_TOKEN)), 403);
    let minted = json_response(&create_key(Some(ADMIN_TOKEN)), 201);
    let key = &minted["data"]["key"];
    let token = minted["data"]["token"].as_str().unwrap();
    let path = format!("/api/v4/keys/{}", key["id"].as_str().unwrap());
    assert_eq!(key["owner_user_id"], OWNER);
    assert_eq!(key["account_user_id"], ACCOUNT);
    assert!(key.get("secret_hash").is_none());
    let identity = json_response(&get("/api/v4/keys/whoami", Some(token)), 200);
    assert_eq!(identity["data"]["authenticated"], true);
    assert_eq!(identity["data"]["scopes"], json!(["conversations"]));
    json_response(
        &request_with_body(
            server.address,
            "PATCH",
            &path,
            Some(USER_TOKEN),
            r#"{"name":"Rejected member update"}"#,
        ),
        403,
    );
    let updated = json_response(
        &request_with_body(
            server.address,
            "PATCH",
            &path,
            Some(ADMIN_TOKEN),
            r#"{"name":"Updated operator fixture key","rate_limit_rpm":120,"rate_limit_tpd":480,"expires_at":4102444800}"#,
        ),
        200,
    );
    assert_eq!(
        updated["data"]["key"]["name"],
        "Updated operator fixture key"
    );
    assert_eq!(updated["data"]["key"]["rate_limit_rpm"], 120);
    assert_eq!(updated["data"]["key"]["rate_limit_tpd"], 480);
    assert_eq!(
        updated["data"]["key"]["expires_at"].as_f64(),
        Some(4_102_444_800.0)
    );
    assert_eq!(
        updated["data"]["key"]["metadata"],
        json!({"source":"fixture"})
    );
    assert_eq!(
        json_response(&get(&path, Some(ADMIN_TOKEN)), 200)["data"]["key"],
        updated["data"]["key"]
    );
    let updated_metadata = json_response(
        &request_with_body(
            server.address,
            "PATCH",
            &path,
            Some(ADMIN_TOKEN),
            r#"{"metadata":{"source":"updated"},"expires_at":null}"#,
        ),
        200,
    );
    assert_eq!(
        updated_metadata["data"]["key"]["metadata"],
        json!({"source":"updated"})
    );
    assert!(updated_metadata["data"]["key"]["expires_at"].is_null());
    if client.backend() == StorageBackend::Sqlite {
        let payload = json!({"owner_user_id":OWNER,"tenant_id":"","credential_id":key["id"],
            "updates":{"scopes":["conversations","admin"]}});
        let mut signed = json!({
            "user_id":OWNER,
            "actor":{"kind":"credential","owner_user_id":OWNER,"credential_id":"admin-user-fixture-admin","tenant_id":""},
            "operator_key": payload,
        });
        let write = |payload: &Value, id| {
            client.command("credential.update", payload.as_object(), Some(id), None)
        };
        assert_eq!(
            write(&payload, "operator-key:raw-patch").unwrap_err().code,
            "database_unsupported"
        );
        assert_eq!(
            write(&signed, "operator-key:change-tier").unwrap_err().code,
            "database_forbidden"
        );
        signed["user_id"] = json!(OWNER + 1);
        assert_eq!(
            write(&signed, "operator-key:wrong-requester")
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        signed["user_id"] = json!(OWNER);
        signed["operator_key"]["updates"] = json!({"name":"Rejected member command"});
        signed["actor"]["credential_id"] = json!("admin-user-fixture-member");
        assert_eq!(
            write(&signed, "operator-key:member-patch")
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        assert_eq!(
            json_response(&get(&path, Some(ADMIN_TOKEN)), 200)["data"]["key"],
            updated_metadata["data"]["key"]
        );
    }
    json_response(
        &request_with_token(server.address, "DELETE", &path, Some(ADMIN_TOKEN)),
        200,
    );
    json_response(&get("/api/v4/keys/whoami", Some(token)), 401);

    let admin = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/keys",
            Some(ADMIN_TOKEN),
            r#"{"name":"Second administrator key","admin":true}"#,
        ),
        201,
    );
    let admin_path = format!(
        "/api/v4/keys/{}",
        admin["data"]["key"]["id"].as_str().unwrap()
    );
    let admin_scopes = json_response(
        &request_with_body(
            server.address,
            "PATCH",
            &admin_path,
            Some(ADMIN_TOKEN),
            r#"{"scopes":["conversations"]}"#,
        ),
        200,
    );
    assert_eq!(
        admin_scopes["data"]["key"]["scopes"],
        json!(["admin", "conversations"])
    );
    json_response(
        &request_with_token(server.address, "DELETE", &admin_path, Some(ADMIN_TOKEN)),
        200,
    );
}

fn verify_authority_receipts(client: &StorageV2Client) {
    let write =
        |payload: &Value, id| client.command(ADMIN_USER_PATCH, payload.as_object(), Some(id), None);
    let mut patch = json!({
        "user_id":NEIGHBOR,
        "owner_user_id":OWNER + 1,
        "actor":{"kind":"credential","owner_user_id":OWNER,"credential_id":"admin-user-fixture-admin","tenant_id":""},
        "role":"user",
    });
    let first = write(&patch, "admin-patch:set-role").unwrap();
    assert_eq!(first["role"], "user");
    assert_eq!(first["status"], "suspended");

    let mut status = patch.clone();
    status.as_object_mut().unwrap().remove("role");
    status["status"] = json!("active");
    let second = write(&status, "admin-patch:set-status").unwrap();
    assert_eq!(second["role"], "user");
    assert_eq!(second["status"], "active");
    assert_eq!(write(&patch, "admin-patch:set-role").unwrap(), first);

    patch["role"] = json!("admin");
    assert_eq!(
        write(&patch, "admin-patch:set-role").unwrap_err().code,
        "database_conflict"
    );
    let mut invalid_status = patch.clone();
    invalid_status["status"] = json!("not-a-status");
    assert!(write(&invalid_status, "admin-patch:invalid-status").is_err());

    let mut wrong_owner = patch.clone();
    wrong_owner["owner_user_id"] = json!(OWNER);
    assert_eq!(
        write(&wrong_owner, "admin-patch:wrong-owner")
            .unwrap_err()
            .code,
        "database_forbidden",
    );
    patch["actor"]["credential_id"] = json!("admin-user-fixture-member");
    assert_eq!(
        write(&patch, "admin-patch:member").unwrap_err().code,
        "database_forbidden",
    );
}
