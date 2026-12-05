//! Verifies password login, issued cookie, and logout through each storage backend.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const OWNER: u64 = 2;
const ACCOUNT: &str = "password-session-fixture";
const EMAIL: &str = "password-session@example.test";
const OTHER_EMAIL: &str = "password-session-other@example.test";
const PASSWORD: &str = "local-password-fixture-2026";
const PASSWORD_HASH: &str = "pbkdf2$74101d389a87b1b74d7dd752bc98bf33$2ae26dded803c030c55b0302609b8235adf98ea358af7a81da163577231fcce6";
const LEGACY_BCRYPT_HASH: &str =
    "bcrypt$$2b$04$abcdefghijklmnopqrstuuYqUj3vO3IUSd1eu.X5lWxMKrbHLov9W";

#[test]
fn sqlite_password_session_authenticates_and_revokes() {
    verify_sqlite("sqlite-password-session", PASSWORD_HASH);
}

#[test]
fn sqlite_legacy_bcrypt_session_authenticates_and_revokes() {
    verify_sqlite("sqlite-legacy-bcrypt-session", LEGACY_BCRYPT_HASH);
}

fn verify_sqlite(fixture: &str, password_hash: &str) {
    let root = scratch(fixture);
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(password_hash, |payload| {
        sidecar.seed("tenant.user.create", payload, ACCOUNT)
    });
    let other = sidecar.seed("tenant.user.create", json!({
        "user_id":"other-password-session-fixture","email":OTHER_EMAIL,"password_hash":password_hash,
        "display_name":"Other owner","role":"user","created_at":100,
    }), "other-password-session-fixture");
    assert_eq!(other["owner_user_id"], OWNER + 1);
    verify(
        root.clone(),
        json!({
            "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":OWNER,
        }),
        true,
    );
    let client = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        OWNER,
    )
    .unwrap();
    let before = sidecar.query_fixture("tenant.user.get", json!({"user_id":ACCOUNT}));
    assert!(before["last_login_at"]
        .as_u64()
        .is_some_and(|time| time > 0));
    let digest = |value: &str| format!("{:x}", Sha256::digest(value));
    let mut mint = json!({
        "user_id":OWNER,"account_user_id":ACCOUNT,"password_record_digest":digest("outdated"),
        "role":"user","model_relay":true,"credential_id":"expired-verification-fixture",
        "prefix":"tofu_live_","secret_hash":digest("never-issued-session"),"created_at":101.0,
    });
    let write = |payload: &Value, receipt| {
        client.command(
            "credential.create",
            payload.as_object(),
            Some(receipt),
            None,
        )
    };
    assert!(write(&mint, "password-session:stale-hash")
        .unwrap()
        .is_null());
    mint["password_record_digest"] = json!(digest(password_hash));
    mint["role"] = json!("admin");
    assert!(write(&mint, "password-session:stale-role")
        .unwrap()
        .is_null());
    let after = sidecar.query_fixture("tenant.user.get", json!({"user_id":ACCOUNT}));
    assert_eq!(after["last_login_at"], before["last_login_at"]);
    assert!(sidecar
        .query_fixture(
            "credential.get",
            json!({
                "owner_user_id":OWNER,"tenant_id":"","credential_id":"expired-verification-fixture",
            })
        )
        .is_null());
    mint["role"] = json!("user");
    mint["credential_id"] = json!("delayed-verification-fixture");
    let created = write(&mint, "password-session:delayed").unwrap();
    assert_eq!(created["id"], "delayed-verification-fixture");
    let latest = sidecar.query_fixture("tenant.user.get", json!({"user_id":ACCOUNT}));
    assert_eq!(latest["last_login_at"], before["last_login_at"]);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_password_session_authenticates_and_revokes() {
    verify_native("tofudb-password-session", PASSWORD_HASH);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_legacy_bcrypt_session_authenticates_and_revokes() {
    verify_native("tofudb-legacy-bcrypt-session", LEGACY_BCRYPT_HASH);
}

#[cfg(target_os = "linux")]
fn verify_native(fixture: &str, password_hash: &str) {
    let root = scratch(fixture);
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
    seed(password_hash, |payload| {
        client
            .command(
                "tenant.user.create",
                payload.as_object(),
                Some(ACCOUNT),
                None,
            )
            .unwrap()
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":OWNER,"tenantId":1}),
        false,
    );
}

fn seed(password_hash: &str, create: impl FnOnce(Value) -> Value) {
    let account = create(json!({
        "user_id":ACCOUNT,"email":EMAIL,"password_hash":password_hash,
        "display_name":"Password fixture","role":"user","created_at":100,
    }));
    assert_eq!(account["owner_user_id"], OWNER);
}

fn verify(root: PathBuf, connection: Value, sqlite: bool) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command
            .env("TOFU_AUTH_MODE", "multi-user")
            .env("TOFUDB_OWNER_ID", OWNER.to_string());
    });
    let login = |email, password| {
        request_with_body(
            server.address,
            "POST",
            "/api/v4/users/login",
            None,
            &json!({"email":email,"password":password}).to_string(),
        )
    };
    let response = login(EMAIL, PASSWORD);
    let signed_in = json_response(&response, 200);
    let token = signed_in["data"]["token"].as_str().unwrap();
    assert_eq!(signed_in["data"]["user"]["id"], ACCOUNT);
    assert!(signed_in["data"]["user"].get("password_hash").is_none());
    let (headers, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers
        .lines()
        .any(|line| line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("set-cookie")
                && value
                    .trim_start()
                    .starts_with(&format!("tofu_session={token};"))
                && value.contains("HttpOnly")
        })));
    for (email, password) in [(EMAIL, "incorrect"), ("unknown@example.test", PASSWORD)] {
        let denied = json_response(&login(email, password), 401);
        assert_eq!(denied["detail"], "Invalid email or password");
    }
    if sqlite {
        let denied = json_response(&login(OTHER_EMAIL, PASSWORD), 401);
        assert_eq!(denied["detail"], "Invalid email or password");
    }
    let identity = |token| {
        json_response(
            &request_with_token(server.address, "GET", "/api/v4/keys/whoami", Some(token)),
            200,
        )
    };
    let known = identity(token);
    assert_eq!(known["data"]["authenticated"], true);
    assert_eq!(known["data"]["owner_id"], OWNER);
    assert_eq!(known["data"]["account_user_id"], ACCOUNT);
    json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/users/logout",
            Some(token),
            "{}",
        ),
        200,
    );
    json_response(
        &request_with_token(server.address, "GET", "/api/v4/keys/whoami", Some(token)),
        401,
    );
}
