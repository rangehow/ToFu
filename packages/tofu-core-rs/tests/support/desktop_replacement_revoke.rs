//! Real desktop token revocation with an active node and a staged replacement.

use super::{
    fs, json, now_unix_ms, sqlite_fixture_command, unique_test_dir, ComposedHttp, IsolatedTofuDb,
    SqlSidecar, Value, OWNER_ID, WATCHDOG,
};
use sha2::{Digest, Sha256};
use std::time::Instant;

const OWNER_TOKEN: &str = "tofu_live_desktop_revoke_replacement_owner_fixture";
const NODE: &str = "desktop-revoke-replacement";
const OTHER_NODE: &str = "independent-node";

#[test]
fn public_tofudb_revoke_pending_desktop_replacement_preserves_active_node() {
    revoke_with_pending_replacement(false, false);
}

#[test]
fn public_sqlite_revoke_pending_desktop_replacement_preserves_active_node() {
    revoke_with_pending_replacement(true, false);
}

#[test]
fn public_tofudb_revoke_active_desktop_with_pending_replacement_retires_both() {
    revoke_with_pending_replacement(false, true);
}

#[test]
fn public_sqlite_revoke_active_desktop_with_pending_replacement_retires_both() {
    revoke_with_pending_replacement(true, true);
}

#[test]
fn public_tofudb_remove_desktop_with_pending_replacement_disconnects_and_retires_both() {
    exercise_desktop_detachment(false, Action::RemoveNode);
}

#[test]
fn public_sqlite_remove_desktop_with_pending_replacement_rolls_back_and_retries() {
    exercise_desktop_detachment(true, Action::RemoveNode);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Action {
    RevokePending,
    RevokeActive,
    RemoveNode,
    RejectReplacement,
    SupersedeReplacement,
}

#[test]
fn public_tofudb_reject_desktop_replacement_preserves_active_binding() {
    exercise_desktop_detachment(false, Action::RejectReplacement);
}

#[test]
fn public_sqlite_reject_desktop_replacement_preserves_active_binding() {
    exercise_desktop_detachment(true, Action::RejectReplacement);
}

#[test]
fn public_tofudb_pairing_retires_a_superseded_pending_binding() {
    exercise_desktop_detachment(false, Action::SupersedeReplacement);
}

#[test]
fn public_sqlite_pairing_retires_a_superseded_pending_binding() {
    exercise_desktop_detachment(true, Action::SupersedeReplacement);
}

fn mint_pairing_code(app: &ComposedHttp) -> String {
    app.request(
        "POST",
        "/api/v4/desktop/pair-code",
        OWNER_TOKEN,
        Some(json!({})),
        201,
    )["data"]["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn redeem_pairing_code(app: &ComposedHttp, code: &str, name: &str, status: u16) -> Value {
    app.request_with_auth(
        "POST",
        "/api/desktop/pair",
        "",
        Some(json!({"code":code, "node_id":NODE, "name":name, "kind":"server"})),
        &[status],
    )["data"]
        .clone()
}

fn pair(app: &ComposedHttp, name: &str) -> Value {
    redeem_pairing_code(app, &mint_pairing_code(app), name, 201)
}

fn poll(app: &ComposedHttp, token: &str, status: u16) -> Value {
    app.request_with_auth(
        "POST",
        "/api/desktop/poll",
        &format!("X-Bridge-Secret: {token}"),
        Some(json!({
            "agent":{"agent_id":NODE,"protocol_version":3,"execution_slots":1,"active_command_ids":[]},
        })),
        &[status],
    )
}

fn write_schema(sidecar: &SqlSidecar, statement: &str) {
    sidecar
        .backend
        .command(
            "test.desktop_detachment_schema",
            "",
            None,
            &|session| {
                session.execute(statement, &[])?;
                Ok(Value::Null)
            },
            Instant::now() + WATCHDOG,
            false,
            None,
        )
        .unwrap();
}

fn revoke_with_pending_replacement(sqlite: bool, revoke_active: bool) {
    let action = if revoke_active {
        Action::RevokeActive
    } else {
        Action::RevokePending
    };
    exercise_desktop_detachment(sqlite, action);
}

fn exercise_desktop_detachment(sqlite: bool, action: Action) {
    let revoke_active = matches!(action, Action::RevokeActive | Action::RemoveNode);
    let root = unique_test_dir("desktop-revoke-replacement");
    let storage = root.join("storage.json");
    let mut native = (!sqlite).then(|| IsolatedTofuDb::open_or_init(root.join("db")));
    let mut sql = sqlite.then(|| SqlSidecar::start(&root, &storage));
    if let Some(native) = &native {
        native.write_storage_config(&storage);
    }
    let issue = |operation, id, payload: Value| match &sql {
        Some(sidecar) => sqlite_fixture_command(&sidecar.backend, operation, id, payload),
        None => {
            native
                .as_ref()
                .unwrap()
                .client()
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap();
        }
    };
    issue(
        "credential.create",
        "owner-for-paired-revocation",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"revoke-owner",
            "name":"revoke-owner","prefix":"tofu_live_","scopes":["admin"],
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            "secret_hash":format!("{:x}", Sha256::digest(OWNER_TOKEN)),
        }),
    );

    let app = ComposedHttp::start(&root, &storage);
    let active = pair(&app, "Currently connected");
    let active_id = active["id"].as_str().unwrap();
    let active_token = active["token"].as_str().unwrap();
    let confirm = format!("/api/v4/desktop/nodes/{NODE}/confirm");
    app.request("POST", &confirm, OWNER_TOKEN, Some(json!({})), 200);
    assert!(poll(&app, active_token, 200).get("node").is_none());

    let ceiling = json!({"write":true,"exec":false,"gui":false,"egress":false,"codex_login":false});
    let policy = json!({
        "version":1, "owner":OWNER_ID,
        "ceilings":{(NODE):ceiling,(OTHER_NODE):ceiling},
        "defaults":{"server":NODE,"computer":OTHER_NODE,"browser":null},
    });
    issue(
        "record.put",
        "revoke-preserves-unrelated-policy",
        json!({
            "namespace":"desktop.device_policy.v1", "key":OWNER_ID.to_string(),
            "value":policy,"expected_version":1,
        }),
    );

    let pending = pair(&app, "Awaiting confirmation");
    let pending_id = pending["id"].as_str().unwrap();
    let pending_token = pending["token"].as_str().unwrap();
    assert_ne!(active_id, pending_id);
    assert_eq!(
        poll(&app, pending_token, 200)["node"],
        json!({"state":"pending_confirmation","fingerprint":pending["fingerprint"]}),
    );

    let superseding = if action == Action::SupersedeReplacement {
        let code = mint_pairing_code(&app);
        let name = "Later staged replacement";
        let key = format!("{OWNER_ID}:{pending_id}");
        let set_binding = |target: &str, version, command| {
            issue(
                "record.put",
                command,
                json!({
                    "namespace":"desktop.node.credential.v1", "key":key, "expected_version":version,
                    "value":{"version":1,"owner":OWNER_ID,"credentialId":pending_id,"nodeId":target},
                }),
            )
        };
        set_binding(OTHER_NODE, 1, "supersession-wrong-pending-binding");
        redeem_pairing_code(&app, &code, name, 409);
        assert!(poll(&app, active_token, 200).get("node").is_none());
        assert_eq!(
            poll(&app, pending_token, 200)["node"]["fingerprint"],
            pending["fingerprint"]
        );
        set_binding(NODE, 2, "supersession-restored-pending-binding");
        if let Some(sidecar) = &sql {
            write_schema(sidecar, concat!(
                "CREATE TRIGGER force_superseded_binding_failure BEFORE DELETE ON storage_records ",
                "WHEN OLD.namespace = 'desktop.node.credential.v1' BEGIN ",
                "SELECT RAISE(ABORT, 'test-only failure retiring the previous staged binding'); END",
            ));
            redeem_pairing_code(&app, &code, name, 500);
            assert!(poll(&app, active_token, 200).get("node").is_none());
            assert_eq!(
                poll(&app, pending_token, 200)["node"]["fingerprint"],
                pending["fingerprint"]
            );
            write_schema(sidecar, "DROP TRIGGER force_superseded_binding_failure");
        }
        Some(redeem_pairing_code(&app, &code, name, 201))
    } else {
        None
    };

    if action == Action::RejectReplacement {
        let reject = format!("/api/v4/desktop/nodes/{NODE}/reject");
        let binding_key = format!("{OWNER_ID}:{pending_id}");
        let set_binding = |target: &str, version, command| {
            issue(
                "record.put",
                command,
                json!({
                    "namespace":"desktop.node.credential.v1", "key":binding_key,
                    "expected_version":version,
                    "value":{"version":1, "owner":OWNER_ID, "credentialId":pending_id, "nodeId":target},
                }),
            )
        };
        set_binding(OTHER_NODE, 1, "replacement-reject-inconsistent-binding");
        app.request("POST", &reject, OWNER_TOKEN, Some(json!({})), 409);
        assert!(poll(&app, active_token, 200).get("node").is_none());
        assert_eq!(
            poll(&app, pending_token, 200)["node"]["fingerprint"],
            pending["fingerprint"]
        );
        set_binding(NODE, 2, "replacement-reject-restored-binding");
        if let Some(sidecar) = &sql {
            write_schema(
                sidecar,
                concat!(
                "CREATE TRIGGER force_replacement_reject_failure BEFORE UPDATE ON storage_records ",
                "WHEN OLD.namespace = 'desktop.node.v1' BEGIN ",
                "SELECT RAISE(ABORT, 'test-only failure clearing the replacement slot'); END",
            ),
            );
            app.request("POST", &reject, OWNER_TOKEN, Some(json!({})), 500);
            assert!(poll(&app, active_token, 200).get("node").is_none());
            assert_eq!(
                poll(&app, pending_token, 200)["node"]["fingerprint"],
                pending["fingerprint"]
            );
            write_schema(sidecar, "DROP TRIGGER force_replacement_reject_failure");
        }
        let rejection = app.request("POST", &reject, OWNER_TOKEN, Some(json!({})), 200);
        assert_eq!(rejection["data"]["node_id"], NODE);
        assert_eq!(rejection["data"]["state"], "active");
        assert_eq!(
            rejection["data"]["revoked_credentials"],
            json!([pending_id])
        );
        assert_eq!(rejection["data"]["disconnected"], json!([]));
        app.request("POST", &reject, OWNER_TOKEN, Some(json!({})), 409);
    } else if action == Action::RemoveNode {
        let remove = format!("/api/v4/desktop/nodes/{NODE}");
        let client = if let Some(sidecar) = &sql {
            sidecar.client(&storage)
        } else {
            native.as_ref().unwrap().client()
        };
        let stale = json!({
            "namespace":"desktop.pairing.v1", "user_id":OWNER_ID,
            "native_desktop_token_detach":{
                "credential_id":active_id, "tenant":"", "removal":{"node_id":NODE,"version":1}
            },
        });
        let failure = client
            .command(
                "record.put",
                stale.as_object(),
                Some("remove-stale-node-witness"),
                None,
            )
            .unwrap_err();
        assert_eq!(failure.code, "database_conflict");
        drop(client);
        assert!(poll(&app, active_token, 200).get("node").is_none());
        assert_eq!(
            poll(&app, pending_token, 200)["node"]["fingerprint"],
            pending["fingerprint"]
        );

        if let Some(sidecar) = &sql {
            write_schema(
                sidecar,
                concat!(
                    "CREATE TRIGGER force_node_removal_failure BEFORE DELETE ON storage_records ",
                    "WHEN OLD.namespace = 'desktop.node.v1' BEGIN ",
                    "SELECT RAISE(ABORT, 'test-only failure retiring a desktop'); END",
                ),
            );
            app.request("DELETE", &remove, OWNER_TOKEN, None, 500);
            assert!(poll(&app, active_token, 200).get("node").is_none());
            assert_eq!(
                poll(&app, pending_token, 200)["node"]["fingerprint"],
                pending["fingerprint"]
            );
            write_schema(sidecar, "DROP TRIGGER force_node_removal_failure");
        }
        let response = app.request("DELETE", &remove, OWNER_TOKEN, None, 200);
        assert_eq!(response["data"]["removed"], NODE);
        assert_eq!(response["data"]["credential"], active_id);
        assert_eq!(response["data"]["disconnected"], json!([NODE]));
        app.request("DELETE", &remove, OWNER_TOKEN, None, 404);
    } else if superseding.is_none() {
        let revoked_id = if revoke_active { active_id } else { pending_id };
        let revoke = format!("/api/v4/desktop/token/{revoked_id}");
        let response = app.request("DELETE", &revoke, OWNER_TOKEN, None, 200);
        assert_eq!(response["data"]["revoked"], revoked_id);
    }
    poll(&app, pending_token, 401);
    if revoke_active {
        poll(&app, active_token, 401);
    } else {
        assert!(poll(&app, active_token, 200).get("node").is_none());
    }
    drop(app);

    if let Some(authority) = native.take() {
        authority.shutdown();
        let reopened = IsolatedTofuDb::open_or_init(root.join("db"));
        reopened.write_storage_config(&storage);
        native = Some(reopened);
    }
    if let Some(authority) = sql.take() {
        drop(authority);
        sql = Some(SqlSidecar::start(&root, &storage));
    }
    let app = ComposedHttp::start(&root, &storage);
    let get = |namespace, key| {
        let payload = json!({"namespace":namespace,"key":key});
        match &sql {
            Some(sidecar) => {
                let spec = &tofu_sql_authority::ops::registry()["record.get"];
                sidecar
                    .backend
                    .query(
                        |session| (spec.handler)(session, payload.as_object().unwrap()),
                        Instant::now() + WATCHDOG,
                    )
                    .unwrap()
            }
            None => native
                .as_ref()
                .unwrap()
                .client()
                .query("record.get", payload.as_object(), None, None)
                .unwrap(),
        }
    };
    let node = || get("desktop.node.v1", format!("{OWNER_ID}:{NODE}"))["value"].clone();
    let binding = |id| get("desktop.node.credential.v1", format!("{OWNER_ID}:{id}"));
    let stored_policy = get("desktop.device_policy.v1", OWNER_ID.to_string());
    poll(&app, pending_token, 401);
    assert!(
        binding(pending_id).is_null(),
        "the retired pending binding must be removed"
    );

    if revoke_active {
        assert!(node().is_null());
        assert!(binding(active_id).is_null());
        poll(&app, active_token, 401);
        assert_eq!(stored_policy["version"], 3);
        assert!(stored_policy["value"]["ceilings"].get(NODE).is_none());
        assert!(stored_policy["value"]["defaults"]["server"].is_null());
        assert_eq!(stored_policy["value"]["ceilings"][OTHER_NODE], ceiling);
        assert_eq!(stored_policy["value"]["defaults"]["computer"], OTHER_NODE);
        if action == Action::RemoveNode {
            let rejected = pair(&app, "A first pairing to reject");
            let rejected_id = rejected["id"].as_str().unwrap();
            let rejected_token = rejected["token"].as_str().unwrap();
            assert_eq!(
                poll(&app, rejected_token, 200)["node"]["state"],
                "pending_confirmation"
            );
            let rejection = app.request(
                "POST",
                &format!("/api/v4/desktop/nodes/{NODE}/reject"),
                OWNER_TOKEN,
                Some(json!({})),
                200,
            );
            assert_eq!(rejection["data"]["state"], "removed");
            assert_eq!(
                rejection["data"]["revoked_credentials"],
                json!([rejected_id])
            );
            assert_eq!(rejection["data"]["disconnected"], json!([]));
            poll(&app, rejected_token, 401);
            assert!(node().is_null());
            assert!(binding(rejected_id).is_null());
        }
    } else {
        assert_eq!(node()["state"], "active");
        assert_eq!(node()["credentialId"], active_id);
        assert_eq!(node()["fingerprint"], active["fingerprint"]);
        if superseding.is_none() {
            assert!(node()["replacement"].is_null());
        }
        assert_eq!(binding(active_id)["value"]["nodeId"], NODE);
        assert_eq!(stored_policy["version"], 2);
        assert_eq!(stored_policy["value"], policy);
        assert!(poll(&app, active_token, 200).get("node").is_none());

        let another = superseding.unwrap_or_else(|| pair(&app, "A later replacement"));
        assert_ne!(another["id"], pending_id);
        assert_eq!(node()["replacement"]["credentialId"], another["id"]);
        let another_token = another["token"].as_str().unwrap();
        assert_eq!(
            poll(&app, another_token, 200)["node"]["fingerprint"],
            another["fingerprint"]
        );
        let pending_version =
            get("desktop.node.v1", format!("{OWNER_ID}:{NODE}"))["version"].clone();
        app.request("POST", &confirm, OWNER_TOKEN, Some(json!({})), 200);
        if action == Action::RejectReplacement {
            let client = if let Some(sidecar) = &sql {
                sidecar.client(&storage)
            } else {
                native.as_ref().unwrap().client()
            };
            let stale = json!({
                "namespace":"desktop.pairing.v1", "user_id":OWNER_ID,
                "native_desktop_token_detach":{
                    "credential_id":another["id"], "tenant":"",
                    "removal":{"node_id":NODE,"version":pending_version,"slot":"replacement"}
                },
            });
            let error = client
                .command(
                    "record.put",
                    stale.as_object(),
                    Some("reject-after-promoted-replacement"),
                    None,
                )
                .unwrap_err();
            assert_eq!(error.code, "database_conflict");
            assert_eq!(node()["credentialId"], another["id"]);
        }
        assert!(poll(&app, another_token, 200).get("node").is_none());
        poll(&app, active_token, 401);
    }

    drop(app);
    drop(sql);
    if let Some(native) = native {
        native.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}
