//! Existing owned OAuth account metadata commands use the durable routing revision.

use super::{knowledge_batch_upload::json_response, *};
use tofu_oauth::accounts::{accounts_apply_plan_add, ACCOUNT_FIELD};

const COMMANDS: &str = "/api/v4/oauth/accounts/commands";
const ACCOUNTS: &str = "/api/v4/oauth/accounts?provider=codex";
const FIRST: &str = "oa_11111111111111111111111111111111";
const SECOND: &str = "oa_22222222222222222222222222222222";
const FOREIGN: &str = "oa_44444444444444444444444444444444";
const FIRST_SECRET: &str = "oauth_11111111111111111111111111111111";
const SECOND_SECRET: &str = "oauth_22222222222222222222222222222222";

#[test]
fn sqlite_oauth_account_metadata_commands() {
    let root = scratch("sqlite-oauth-account-metadata");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    assert_eq!(
        sidecar.seed(
            "model_routing.commit",
            foreign_routing(),
            "foreign-oauth-metadata"
        )["revision"],
        1
    );
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify(
        root,
        connection,
        |operation, payload, id| sidecar.seed(operation, payload, id),
        |operation, payload| sidecar.query_fixture(operation, payload),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_oauth_account_metadata_commands() {
    let root = scratch("tofudb-oauth-account-metadata");
    {
        let foreign = start_native_authority_for_owner(&root, 2, false);
        let config = json!({"host":"127.0.0.1", "port":foreign.address.port(), "token":TOKEN, "ownerId":2, "tenantId":1});
        let client = swarm_dispatch::connect_authority(&root, &config);
        let committed = client
            .command(
                "model_routing.commit",
                foreign_routing().as_object(),
                Some("foreign-oauth-metadata"),
                None,
            )
            .unwrap();
        assert_eq!(committed["revision"], 1);
    }
    let authority = serve_native_authority_for_owner(&root, 1, false);
    let connection = json!({"host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(
        root,
        connection,
        |operation, payload, id| {
            client
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
        |operation, boundary| {
            client
                .query(operation, boundary.as_object(), None, None)
                .unwrap()
        },
    );
}

fn foreign_routing() -> Value {
    let mut routing = paper_podcast_reads::routing(SocketAddr::from(([127, 0, 0, 1], 9)), false, 1);
    routing["owner_user_id"] = json!(2);
    routing["document"]["subscription_accounts"] = json!([{
        "provider":"antigravity", "account_id":FOREIGN, "subject_fingerprint":"d".repeat(64),
        "method":"local_cli", "alias":"Foreign", "expires_at":4_102_444_800u64,
        "is_default":true, "secret_reference":"", "credential_id":"",
    }]);
    routing
}

#[test]
fn sqlite_kimi_plan_account_metadata() {
    let root = scratch("sqlite-kimi-plan-metadata");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify_kimi_plan_metadata(
        root,
        connection,
        |operation, payload, id| sidecar.seed(operation, payload, id),
        |operation, payload| sidecar.query_fixture(operation, payload),
    );
}

#[test]
fn tofudb_kimi_plan_account_metadata() {
    let root = scratch("tofudb-kimi-plan-metadata");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_kimi_plan_metadata(
        root,
        connection,
        |operation, payload, id| {
            client
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
        |operation, payload| {
            client
                .query(operation, payload.as_object(), None, None)
                .unwrap()
        },
    );
}

fn verify_kimi_plan_metadata(
    root: PathBuf,
    connection: Value,
    seed: impl Fn(&str, Value, &str) -> Value,
    query: impl Fn(&str, Value) -> Value,
) {
    let mut routing = paper_podcast_reads::routing(SocketAddr::from(([127, 0, 0, 1], 9)), false, 1);
    let document = &mut routing["document"];
    let retained = json!({"provider":"kimi","account_id":FOREIGN,"subject_fingerprint":"c".repeat(64),
        "secret_reference":FIRST_SECRET,"alias":"Retained OAuth","is_default":true,
        "expires_at":4_102_444_800u64,"method":"browser","credential_id":""});
    for (field, row) in [
        (
            "providers",
            json!({"provider_id":"kimi_code","name":"Kimi Code","scope":"public"}),
        ),
        (
            "provider_accesses",
            json!({"provider_access_id":"kimi_code","provider_id":"kimi_code","enabled":true,"quota_policy":{}}),
        ),
        (
            "connections",
            json!({"connection_id":"kimi-plan-wire","provider_access_id":"kimi_code",
            "base_url":"https://api.kimi.com/coding/v1","protocol":"openai","priority":1,"enabled":true}),
        ),
        (
            "offerings",
            json!({"offering_id":"kimi-plan-offering","provider_access_id":"kimi_code",
            "identity_state":"confirmed","model":{"creator_id":"local","model_id":"fixture-voice"},
            "capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":1}),
        ),
        (
            "deployments",
            json!({"deployment_id":"kimi-plan-deployment","offering_id":"kimi-plan-offering",
            "connection_id":"kimi-plan-wire","wire_model_id":"fixture","priority":1,"max_output_tokens":256,
            "identity_confidence":"high","probe_status":"passed"}),
        ),
    ] {
        document[field].as_array_mut().unwrap().push(row);
    }
    let mut plan_rows = Vec::new();
    let mut accounts = Vec::new();
    let mut references = Vec::new();
    for suffix in ["a", "b"] {
        let reference = format!("mrs_{}", suffix.repeat(32));
        let credential = format!("cred_{}", suffix.repeat(32));
        let added = accounts_apply_plan_add(
            document,
            &plan_rows,
            "kimi_code",
            "kimi_code",
            &suffix.repeat(64),
            Some(&json!(suffix)),
            &credential,
            &reference,
            "test",
            false,
        )
        .unwrap();
        *document = added["document"].clone();
        plan_rows = added["rows"].as_array().unwrap().clone();
        accounts.push(added["account_id"].as_str().unwrap().to_owned());
        references.push(reference);
    }
    plan_rows.push(retained.clone());
    document[ACCOUNT_FIELD] = json!(plan_rows);

    for reference in references.iter().map(String::as_str).chain([FIRST_SECRET]) {
        assert_eq!(
            seed(
                "model_routing.secret.put",
                json!({"owner_user_id":1,"tenant_id":"",
            "secret_reference":reference,"ciphertext":"opaque-kimi-metadata-fixture","updated_at":1.0}),
                reference
            )["secret_reference"],
            reference
        );
    }
    assert_eq!(
        seed(
            "model_routing.commit",
            routing,
            "kimi-plan-metadata-fixture"
        )["revision"],
        1
    );
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let inventory_path = "/api/v4/oauth/accounts?provider=kimi";
    let read = || json_response(&get(server.address, inventory_path), 200)["data"].clone();
    let command = |action: &str, id: &str, revision: &Value, alias: Option<&str>| {
        let mut payload =
            json!({"action":action,"provider":"kimi","account_id":id,"expected_revision":revision});
        if let Some(alias) = alias {
            payload["alias"] = json!(alias);
        }
        request_with_body(server.address, "POST", COMMANDS, None, &payload.to_string())
    };
    let initial = read();
    assert!(initial["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["account_id"] == accounts[1]));
    let rename = command(
        "rename",
        &accounts[1],
        &initial["revision"],
        Some("  Work  "),
    );
    let selected = command("default", &accounts[1], &read()["revision"], None);
    let removed = command("remove", &accounts[0], &read()["revision"], None);
    assert!(
        [&rename, &selected, &removed]
            .iter()
            .all(|reply| reply.starts_with("HTTP/1.1 200 ")),
        "rename: {rename}\ndefault: {selected}\nremove: {removed}",
    );
    assert_eq!(read()["revision"], 4);
    let document = || {
        query(
            "model_routing.get",
            json!({"owner_user_id":1,"tenant_id":""}),
        )["document"]
            .clone()
    };
    let load_secret = |reference: &str| {
        query(
            "model_routing.secret.get",
            json!({"owner_user_id":1,"tenant_id":"","secret_reference":reference}),
        )
    };
    let rows = document()[ACCOUNT_FIELD].as_array().unwrap().clone();
    assert!(rows.contains(&retained));
    assert!(rows.iter().any(|row| row["account_id"] == accounts[1]
        && row["alias"] == "Work"
        && row["is_default"] == true));
    assert!(load_secret(&references[0]).is_null());
    assert_eq!(
        load_secret(&references[1])["secret_reference"],
        references[1]
    );
    json_response(&command("remove", &accounts[1], &json!(3), None), 409);
    json_response(&command("remove", &accounts[1], &json!(4), None), 200);
    let after = document();
    assert_eq!(after[ACCOUNT_FIELD], json!([retained]));
    assert_eq!(after["providers"].as_array().unwrap().len(), 1);
    assert_eq!(after["providers"][0]["provider_id"], "fixture");
    assert_eq!(after["models"].as_array().unwrap().len(), 1);
    assert!(load_secret(&references[1]).is_null());
    assert_eq!(load_secret(FIRST_SECRET)["secret_reference"], FIRST_SECRET);
    drop(server);
    let reopened = start_server_at_connection(root, connection, |_, _| {});
    let cold = json_response(&get(reopened.address, inventory_path), 200)["data"].clone();
    assert_eq!(cold["revision"], 5);
    assert!(cold["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["method"] != "api_key"));
}

fn verify(
    root: PathBuf,
    connection: Value,
    seed: impl Fn(&str, Value, &str) -> Value,
    query: impl Fn(&str, Value) -> Value,
) {
    let mut routing = paper_podcast_reads::routing(SocketAddr::from(([127, 0, 0, 1], 9)), false, 1);
    let account = |provider: &str, id: &str, alias: &str, default: bool, subject: &str| {
        let secret = format!("oauth_{}", &id[3..]);
        assert_eq!(
            seed(
                "model_routing.secret.put",
                json!({
                    "owner_user_id":1,"tenant_id":"","secret_reference":secret,
                    "ciphertext":"opaque-test-fixture","updated_at":1.0,
                }),
                &secret
            )["secret_reference"],
            secret
        );
        json!({
            "provider":provider, "account_id":id, "subject_fingerprint":subject.repeat(64),
            "method":"browser", "alias":alias, "expires_at":4_102_444_800u64,
            "is_default":default, "secret_reference":secret, "credential_id":"",
        })
    };
    routing["document"]["subscription_accounts"] = json!([
        account("codex", FIRST, "Primary", true, "a"),
        account(
            "claude",
            "oa_33333333333333333333333333333333",
            "Keep",
            true,
            "c"
        ),
        account("codex", SECOND, "Secondary", false, "b"),
    ]);
    routing["document"]["subscription_accounts"][1]["secret_reference"] = json!(FIRST_SECRET);
    let read_document = || {
        query(
            "model_routing.get",
            json!({"owner_user_id":1,"tenant_id":""}),
        )["document"]
            .clone()
    };
    let read_secret = |reference: &str| {
        query(
            "model_routing.secret.get",
            json!({
                "owner_user_id":1,"tenant_id":"","secret_reference":reference,
            }),
        )
    };
    assert_eq!(
        seed("model_routing.commit", routing, "oauth-metadata-fixture")["revision"],
        1
    );
    let original_document = read_document();
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let read = |path| json_response(&get(server.address, path), 200)["data"].clone();
    let command = |payload: Value| {
        request_with_body(server.address, "POST", COMMANDS, None, &payload.to_string())
    };
    let initial = read(ACCOUNTS);
    assert_eq!(initial["revision"], 1);
    assert_eq!(initial["default_account_id"], FIRST);
    let rename = command(
        json!({"action":"rename", "provider":"codex", "account_id":SECOND,
        "alias":"  Work  ", "expected_revision":1}),
    );
    let revision = read(ACCOUNTS)["revision"].clone();
    let select = command(
        json!({"action":"default", "provider":"codex", "account_id":SECOND,
        "expected_revision":revision}),
    );
    assert!(
        rename.starts_with("HTTP/1.1 200 ") && select.starts_with("HTTP/1.1 200 "),
        "rename: {rename}\ndefault: {select}",
    );
    assert_eq!(json_response(&rename, 200)["data"]["revision"], 2);
    assert_eq!(json_response(&select, 200)["data"]["revision"], 3);
    let final_inventory = read(ACCOUNTS);
    assert_eq!(final_inventory["default_account_id"], SECOND);
    let rows = final_inventory["accounts"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["account_id"] == SECOND
        && row["alias"] == "Work"
        && row["is_default"] == true));
    let claude = read("/api/v4/oauth/accounts?provider=claude");
    assert_eq!(
        claude["default_account_id"],
        "oa_33333333333333333333333333333333"
    );
    json_response(
        &command(
            json!({"action":"default", "provider":"codex", "account_id":FIRST,
        "expected_revision":2}),
        ),
        409,
    );
    json_response(
        &command(
            json!({"action":"default", "provider":"claude", "account_id":SECOND,
        "expected_revision":3}),
        ),
        404,
    );
    json_response(
        &command(
            json!({"action":"rename", "provider":"codex", "account_id":SECOND,
        "expected_revision":3, "alias":null}),
        ),
        400,
    );
    json_response(
        &command(
            json!({"action":"rename", "provider":"antigravity", "account_id":FOREIGN,
        "expected_revision":3, "alias":"Foreign mutation"}),
        ),
        404,
    );
    assert_eq!(read(ACCOUNTS), final_inventory);
    drop(server);

    let cold = start_server_at_connection(root.clone(), connection.clone(), |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let restored = json_response(&get(cold.address, ACCOUNTS), 200)["data"].clone();
    assert_eq!(restored, final_inventory);
    let mut expected_document = original_document;
    expected_document["revision"] = json!(3);
    let expected_rows = expected_document["subscription_accounts"]
        .as_array_mut()
        .unwrap();
    for row in expected_rows {
        if row["account_id"] == FIRST {
            row["is_default"] = json!(false);
        } else if row["account_id"] == SECOND {
            row["is_default"] = json!(true);
            row["alias"] = json!("Work");
        }
    }
    assert_eq!(read_document(), expected_document);
    let remove = |account_id: &str, provider: &str, expected_revision: i64| {
        let payload = json!({"action":"remove", "provider":provider, "account_id":account_id,
            "expected_revision":expected_revision});
        request_with_body(cold.address, "POST", COMMANDS, None, &payload.to_string())
    };
    let first_generation = read_secret(FIRST_SECRET);
    assert_eq!(first_generation["secret_reference"], FIRST_SECRET);
    let second_generation = read_secret(SECOND_SECRET);
    assert_eq!(second_generation["secret_reference"], SECOND_SECRET);
    let deleted_default = remove(SECOND, "codex", 3);
    assert_eq!(json_response(&deleted_default, 200)["data"]["revision"], 4);
    assert!(!deleted_default.contains(SECOND_SECRET));
    let after = json_response(&get(cold.address, ACCOUNTS), 200)["data"].clone();
    assert_eq!(after["revision"], 4);
    assert!(after["default_account_id"].is_null());
    assert_eq!(after["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(after["accounts"][0]["account_id"], FIRST);
    assert!(read_secret(SECOND_SECRET).is_null());
    json_response(&remove(FIRST, "codex", 3), 409);
    json_response(&remove(FOREIGN, "antigravity", 4), 404);
    json_response(&remove(SECOND, "codex", 4), 404);
    assert_eq!(read_document()["revision"], 4);

    let deleted_shared = remove(FIRST, "codex", 4);
    assert_eq!(json_response(&deleted_shared, 200)["data"]["revision"], 5);
    assert_eq!(read_secret(FIRST_SECRET), first_generation);
    let authority = read_document();
    assert!(
        tofu_oauth::accounts::issued_for_account_row(&authority, "codex", "codex", FIRST).is_err()
    );
    assert!(
        tofu_oauth::accounts::issued_for_account_row(&authority, "codex", "codex", SECOND).is_err()
    );
    let expected_rows = expected_document["subscription_accounts"]
        .as_array_mut()
        .unwrap();
    expected_rows.retain(|row| row["provider"] != "codex");
    expected_document["revision"] = json!(5);
    assert_eq!(authority, expected_document);
    drop(cold);

    let restarted = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let inventory = json_response(&get(restarted.address, ACCOUNTS), 200)["data"].clone();
    assert_eq!(inventory["revision"], 5);
    assert_eq!(inventory["accounts"], json!([]));
    assert!(inventory["default_account_id"].is_null());
}
