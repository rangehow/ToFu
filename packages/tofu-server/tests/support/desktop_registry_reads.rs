//! Desktop registry HTTP and storage coverage through the composed server.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const BRIDGE_TOKEN: &str = "tofu_live_desktop_registry_read_fixture";

#[test]
fn desktop_registry_reads_return_only_the_configured_sqlite_owner() {
    let root = scratch("desktop-registry-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    for owner in [1, 2] {
        let node = format!("fixture-{owner}");
        let credential = format!("bridge-{owner}");
        let token = format!("{BRIDGE_TOKEN}_{owner}");
        sidecar.seed(
            "credential.create",
            json!({
                "owner_user_id":owner,"credential_id":credential,"name":credential,"prefix":&token[..18],
                "secret_hash":format!("{:x}",Sha256::digest(token.as_bytes())),"scopes":["agents:bridge"],
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
            }),
            &format!("seed-desktop-credential-{owner}"),
        );
        sidecar.seed(
            "record.put",
            json!({
                "namespace":"desktop.node.v1","key":format!("{owner}:{node}"),"user_id":owner,
                "expected_version":0,"value":{"version":1,"owner":owner,"nodeId":node,
                    "credentialId":credential,"state":"active","name":node,"kind":"computer"},
            }),
            &format!("seed-desktop-node-{owner}"),
        );
        sidecar.seed(
            "record.put",
            json!({
                "namespace":"desktop.device_policy.v1","key":owner.to_string(),"user_id":owner,
                "expected_version":0,"value":{"version":1,"owner":owner,
                    "defaults":{"computer":node,"server":null,"browser":null},"ceilings":{}},
            }),
            &format!("seed-desktop-policy-{owner}"),
        );
    }

    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    let client =
        StorageV2Client::new(read_connection_file(&root.join("storage-connection.json")).unwrap())
            .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let list = |path| json_response(&get(server.address, path), 200);
    let nodes = list("/api/v4/desktop/nodes");
    assert_eq!(nodes["data"]["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(nodes["data"]["nodes"][0]["node_id"], "fixture-1");
    assert_eq!(nodes["data"]["nodes"][0]["credential"]["id"], "bridge-1");
    let devices = list("/api/v4/desktop/devices");
    assert_eq!(devices["data"]["tokens"].as_array().unwrap().len(), 1);
    assert_eq!(devices["data"]["tokens"][0]["id"], "bridge-1");
    let policy = list("/api/v4/devices/defaults");
    assert_eq!(policy["data"]["defaults"]["computer"], "fixture-1");
    assert_eq!(policy["data"]["rev"], 1);
    let change_default = |value: Value| {
        request_with_body(
            server.address,
            "PUT",
            "/api/v4/devices/defaults",
            None,
            &json!({"computer":value}).to_string(),
        )
    };
    let cleared = json_response(&change_default(Value::Null), 200);
    assert!(cleared["data"]["defaults"]["computer"].is_null());
    assert_eq!(cleared["data"]["rev"], 2);
    let restored = json_response(&change_default(json!("fixture-1")), 200);
    assert_eq!(restored["data"]["defaults"]["computer"], "fixture-1");
    assert_eq!(restored["data"]["rev"], 3);
    assert_eq!(
        json_response(&change_default(json!("fixture-1")), 200)["data"],
        restored["data"]
    );
    json_response(&change_default(json!("fixture-2")), 404);
    assert_eq!(
        list("/api/v4/devices/defaults")["data"]["defaults"]["computer"],
        "fixture-1"
    );
    let policy_record = || {
        sidecar.query_fixture(
            "record.get",
            json!({"namespace":"desktop.device_policy.v1", "key":"1"}),
        )
    };
    let before = policy_record();
    let mut forged = before["value"].clone();
    forged["defaults"]["computer"] = json!("fixture-2");
    let payload = json!({
        "namespace":"desktop.device_policy.v1", "key":"1",
        "expected_version":before["version"], "value":forged,
    });
    assert_eq!(
        client
            .command(
                "record.put",
                payload.as_object(),
                Some("forged-default"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict",
    );
    assert_eq!(policy_record(), before);

    assert_eq!(list("/api/v4/desktop/status")["data"]["connected"], false);

    // A command-only v3 poll exercises the real bridge credential without an inventory update.
    let poll = || desktop_poll(server.address, &format!("{BRIDGE_TOKEN}_1"), "fixture-1");
    assert_eq!(json_response(&poll(), 200)["protocol_version"], 3);
    let status = list("/api/v4/desktop/status");
    assert_eq!(status["data"]["connected"], true);
    assert_eq!(status["data"]["agents"][0]["agent_id"], "fixture-1");
    assert_eq!(
        list("/api/v4/desktop/nodes")["data"]["nodes"][0]["online"],
        true
    );

    let query =
        |operation, payload: Value| client.query(operation, payload.as_object(), None, None);
    let owned = query(
        "record.get",
        json!({"namespace":"desktop.node.v1","key":"1:fixture-1"}),
    )
    .unwrap();
    assert_eq!(owned["value"]["credentialId"], "bridge-1");
    let page = query(
        "record.list",
        json!({"namespace":"desktop.node.v1","prefix":"1:","after_key":"1:fixture-0"}),
    )
    .unwrap();
    assert_eq!(page.as_array().unwrap().len(), 1);
    assert_eq!(page[0]["key"], "1:fixture-1");
    let credentials = query("credential.list", json!({"owner_user_id":1,"tenant_id":""})).unwrap();
    assert_eq!(credentials.as_array().unwrap().len(), 1);
    assert_eq!(credentials[0]["id"], "bridge-1");
    assert!(credentials[0].get("secret_hash").is_none());
    for (operation, payload) in [
        (
            "record.get",
            json!({"namespace":"desktop.node.v1","key":"2:fixture-2"}),
        ),
        (
            "record.get",
            json!({"namespace":"desktop.device_policy.v1","key":"2"}),
        ),
        (
            "record.list",
            json!({"namespace":"desktop.node.v1","prefix":"2:"}),
        ),
        (
            "record.list",
            json!({"namespace":"desktop.node.v1","prefix":"1:","after_key":"2:fixture-2"}),
        ),
        (
            "record.list",
            json!({"namespace":"desktop.node.v1","prefix":"1:","before_key":"2:fixture-2"}),
        ),
        (
            "record.get",
            json!({"namespace":"desktop.node.v1","key":"1:fixture-1","tenant_id":"elsewhere"}),
        ),
        ("credential.list", json!({"owner_user_id":2,"tenant_id":""})),
        (
            "credential.list",
            json!({"owner_user_id":1,"tenant_id":"elsewhere"}),
        ),
        (
            "credential.get",
            json!({"owner_user_id":1,"tenant_id":"elsewhere","credential_id":"bridge-1"}),
        ),
    ] {
        assert_eq!(
            query(operation, payload).unwrap_err().code,
            "database_forbidden"
        );
    }
    for (owner, tenant) in [(2, ""), (1, "elsewhere")] {
        let forged = json!({
            "owner_user_id":owner,"tenant_id":tenant,"credential_id":"bridge-1","revoked_at":2,
        });
        assert_eq!(
            client
                .command(
                    "credential.revoke",
                    forged.as_object(),
                    Some("forged-revocation"),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden"
        );
    }

    for (key, scope, digest) in [
        ("regular-key", "conversations", "b"),
        ("unused-bridge", "agents:bridge", "c"),
    ] {
        sidecar.seed(
            "credential.create",
            json!({
                "owner_user_id":1,"credential_id":key,"name":key,"prefix":"fixture",
                "secret_hash":digest.repeat(64),"scopes":[scope],
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":1,
            }),
            &format!("seed-{key}"),
        );
    }
    let revoke = |id| {
        request(
            server.address,
            "DELETE",
            &format!("/api/v4/desktop/token/{id}"),
        )
    };
    json_response(&revoke("bridge-2"), 404);
    json_response(&revoke("regular-key"), 404);
    assert_eq!(
        json_response(&revoke("unused-bridge"), 200)["data"],
        json!({"revoked":"unused-bridge","disconnected":[]})
    );
    assert_eq!(json_response(&poll(), 200)["protocol_version"], 3);
    assert_eq!(
        json_response(&revoke("bridge-1"), 200)["data"],
        json!({"revoked":"bridge-1","disconnected":["fixture-1"]})
    );
    json_response(&poll(), 401);
    json_response(&revoke("bridge-1"), 404);
    let status = list("/api/v4/desktop/status");
    assert_eq!(status["data"]["connected"], false);
    assert_eq!(status["data"]["agents"], json!([]));
    let remaining = query("credential.list", json!({"owner_user_id":1,"tenant_id":""})).unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["id"], "regular-key");
}

#[test]
fn desktop_token_revoke_disconnects_a_paired_tofudb_node() {
    let root = scratch("desktop-revoke-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let server = start_server_in(root, authority.port, |_, _| {});
    let reader = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    verify_paired_revocation(
        &server,
        |_, _, _| {},
        |namespace, key| {
            reader
                .query(
                    "record.get",
                    json!({"namespace":namespace,"key":key,"user_id":1}).as_object(),
                    None,
                    None,
                )
                .unwrap()
        },
    );
}

#[test]
fn desktop_token_revoke_disconnects_a_paired_sqlite_node() {
    let root = scratch("desktop-revoke-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let server = start_server_at_connection(root, connection, |_, _| {});
    verify_paired_revocation(
        &server,
        |key, token, node| {
            sidecar.execute_fixture_sql(
                "CREATE TRIGGER fail_desktop_detach BEFORE DELETE ON storage_records
                 WHEN OLD.namespace = 'desktop.node.credential.v1'
                 BEGIN SELECT RAISE(ABORT, 'desktop detach fault'); END",
            );
            let failed = request(
                server.address,
                "DELETE",
                &format!("/api/v4/desktop/token/{key}"),
            );
            assert!(
                failed.starts_with("HTTP/1.1 4") || failed.starts_with("HTTP/1.1 5"),
                "{failed}"
            );
            json_response(&desktop_poll(server.address, token, node), 200);
            assert_eq!(
                sidecar.query_fixture(
                    "record.get",
                    json!({
                        "namespace":"desktop.node.v1", "key":format!("1:{node}")
                    })
                )["value"]["credentialId"],
                key,
            );
            assert_eq!(
                sidecar.query_fixture(
                    "record.get",
                    json!({
                        "namespace":"desktop.node.credential.v1", "key":format!("1:{key}")
                    })
                )["value"]["nodeId"],
                node,
            );
            sidecar.execute_fixture_sql("DROP TRIGGER fail_desktop_detach");
        },
        |namespace, key| {
            sidecar.query_fixture(
                "record.get",
                json!({"namespace":namespace,"key":key,"user_id":1}),
            )
        },
    );
}

#[test]
fn desktop_patch_persists_a_paired_sqlite_node_name() {
    let root = scratch("desktop-rename-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root.clone(),
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let node = "rename-fixture";
    let code = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/desktop/pair-code",
            None,
            "{}",
        ),
        201,
    );
    let paired = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/desktop/pair",
            None,
            &json!({"code":code["data"]["code"], "node_id":node, "name":"Before"}).to_string(),
        ),
        201,
    );
    let read = || {
        sidecar.query_fixture(
            "record.get",
            json!({
                "namespace":"desktop.node.v1", "key":format!("1:{node}"),
            }),
        )
    };
    let read_policy = || {
        sidecar.query_fixture(
            "record.get",
            json!({
                "namespace":"desktop.device_policy.v1", "key":"1",
            }),
        )
    };
    for (name, state) in [("Pending name", "pending"), ("Confirmed name", "active")] {
        if state == "active" {
            json_response(
                &request_with_body(
                    server.address,
                    "POST",
                    &format!("/api/v4/desktop/nodes/{node}/confirm"),
                    None,
                    "{}",
                ),
                200,
            );
        }
        let before = read();
        let policy = read_policy();
        assert_eq!(
            json_response(
                &request_with_body(
                    server.address,
                    "PATCH",
                    &format!("/api/v4/desktop/nodes/{node}"),
                    None,
                    &json!({"name":format!(" {name} ")}).to_string(),
                ),
                200
            )["data"],
            json!({"node_id":node, "state":state})
        );
        let after = read();
        let mut expected = before["value"].clone();
        expected["name"] = json!(name);
        assert_eq!(after["value"], expected);
        assert_eq!(
            after["version"].as_u64(),
            before["version"].as_u64().map(|v| v + 1)
        );
        assert_eq!(read_policy(), policy);
    }
    let before = read();
    let policy = read_policy();
    let client =
        StorageV2Client::new(read_connection_file(&root.join("storage-connection.json")).unwrap())
            .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let mut forged = before["value"].clone();
    forged["name"] = json!("Forged");
    forged["kind"] = json!("server");
    let request = json!({
        "namespace":"desktop.device_policy.v1", "key":"1", "owner":1,
        "check_only":true, "expected_version":policy["version"], "value":policy["value"],
        "nodes":[{"id":node, "active":true, "credential":paired["data"]["id"],
            "version":before["version"], "next":forged}],
    });
    assert_eq!(
        client
            .command(
                "record.device_policy_commit",
                request.as_object(),
                Some("forged-rename"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict",
    );
    assert_eq!(read(), before);
    assert_eq!(read_policy(), policy);
    let token = paired["data"]["token"].as_str().unwrap();
    json_response(&desktop_poll(server.address, token, node), 200);
}

#[test]
fn desktop_sqlite_ceiling_writes_replay_only_on_the_current_revision() {
    let root = scratch("desktop-ceiling-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root.clone(),
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let node = "ceiling-fixture";
    let code = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/desktop/pair-code",
            None,
            "{}",
        ),
        201,
    );
    let paired = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/desktop/pair",
            None,
            &json!({"code":code["data"]["code"], "node_id":node, "name":"Ceiling fixture"})
                .to_string(),
        ),
        201,
    );
    json_response(
        &request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/desktop/nodes/{node}/confirm"),
            None,
            "{}",
        ),
        200,
    );
    let read = || {
        sidecar.query_fixture(
            "record.get",
            json!({
                "namespace":"desktop.device_policy.v1", "key":"1",
            }),
        )
    };
    let original = read();
    let revision = original["version"].as_u64().unwrap();
    let client =
        StorageV2Client::new(read_connection_file(&root.join("storage-connection.json")).unwrap())
            .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let node_row = sidecar.query_fixture(
        "record.get",
        json!({
            "namespace":"desktop.node.v1", "key":format!("1:{node}"),
        }),
    );
    let mut forged = original["value"].clone();
    forged["last_ceiling_write"] = json!(node);
    forged["ceilings"][node] =
        json!({"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false});
    forged["defaults"]["computer"] = json!(node);
    let payload = json!({
        "namespace":"desktop.device_policy.v1", "key":"1", "owner":1,
        "check_only":false, "expected_version":revision, "value":forged,
        "nodes":[{"id":node, "active":true, "credential":paired["data"]["id"],
            "version":node_row["version"]}],
    });
    assert_eq!(
        client
            .command(
                "record.device_policy_commit",
                payload.as_object(),
                Some("forged-ceiling"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict",
    );
    assert_eq!(read(), original);
    let write = |revision, enabled| {
        request_with_body(
            server.address,
            "PUT",
            &format!("/api/v4/devices/{node}/ceiling"),
            None,
            &json!({"tiers":{"egress":enabled}, "expected_revision":revision}).to_string(),
        )
    };
    json_response(&write(revision, true), 200);
    let granted = read();
    assert_eq!(granted["version"], revision + 1);
    assert_eq!(granted["value"]["ceilings"][node]["egress"], true);
    assert_eq!(granted["value"]["defaults"], original["value"]["defaults"]);
    json_response(&write(revision, true), 200);
    assert_eq!(read(), granted);
    assert_eq!(
        json_response(&write(revision, false), 409)["code"],
        "stale_device_policy"
    );
    assert_eq!(read(), granted);
    json_response(&write(revision + 1, false), 200);
    let withdrawn = read();
    assert_eq!(withdrawn["version"], revision + 2);
    assert_eq!(withdrawn["value"]["ceilings"][node]["egress"], false);
}

#[test]
fn desktop_sqlite_mints_an_owned_bridge_token_once() {
    let root = scratch("desktop-mint-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root.clone(),
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        |_, _| {},
    );
    let minted = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/desktop/token",
            None,
            &json!({"name":" Minted bridge "}).to_string(),
        ),
        201,
    );
    let token = minted["data"]["token"].as_str().unwrap();
    let key = minted["data"]["id"].as_str().unwrap();
    assert!(token.starts_with("tofu_live_"));
    assert_eq!(minted["data"]["name"], "Minted bridge");
    assert_eq!(minted["data"]["scopes"], json!(["agents:bridge"]));
    let client =
        StorageV2Client::new(read_connection_file(&root.join("storage-connection.json")).unwrap())
            .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    for (owner, tenant, scope) in [
        (2, "", "agents:bridge"),
        (1, "foreign", "agents:bridge"),
        (1, "", "admin"),
    ] {
        let forged = json!({
            "owner_user_id":owner, "tenant_id":tenant, "scopes":[scope],
            "credential_id":"forged", "metadata":{},
        });
        assert_eq!(
            client
                .command(
                    "credential.create",
                    forged.as_object(),
                    Some("forged-bridge-mint"),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden"
        );
    }
    let data = json_response(&get(server.address, "/api/v4/desktop/devices"), 200);
    let credentials = data["data"]["tokens"].as_array().unwrap();
    let credential = credentials.iter().find(|item| item["id"] == key).unwrap();
    assert!(credential.get("token").is_none());
    assert!(credential.get("secret_hash").is_none());
    let denied = json!({"owner_user_id":2,"tenant_id":"","credential_id":key});
    assert_eq!(
        client
            .query("credential.get", denied.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden"
    );
    json_response(&desktop_poll(server.address, token, "mint-fixture"), 200);
    json_response(
        &request(
            server.address,
            "DELETE",
            &format!("/api/v4/desktop/token/{key}"),
        ),
        200,
    );
    json_response(&desktop_poll(server.address, token, "mint-fixture"), 401);
}

#[test]
fn adapter_stop_leaves_neighbor_routing_and_clears_its_catalog_in_sqlite() {
    let root = scratch("adapter-stop-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        |_, _| {},
    );
    let node = "adapter-node";
    let code = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/desktop/pair-code",
            None,
            "{}",
        ),
        201,
    );
    let paired = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/desktop/pair",
            None,
            &json!({"code":code["data"]["code"], "node_id":node}).to_string(),
        ),
        201,
    );
    json_response(
        &request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/desktop/nodes/{node}/confirm"),
            None,
            "{}",
        ),
        200,
    );
    let policy = sidecar.query_fixture(
        "record.get",
        json!({
            "namespace":"desktop.device_policy.v1", "key":"1",
        }),
    );
    json_response(
        &request_with_body(
            server.address,
            "PUT",
            &format!("/api/v4/devices/{node}/ceiling"),
            None,
            &json!({"tiers":{"egress":true}, "expected_revision":policy["version"]}).to_string(),
        ),
        200,
    );
    for reference in ["retired-secret", "shared-secret"] {
        sidecar.seed(
            "model_routing.secret.put",
            json!({
                "owner_user_id":1,"tenant_id":"","secret_reference":reference,
                "ciphertext":"opaque-test-fixture","updated_at":1.0,
            }),
            reference,
        );
    }
    let revision = sidecar.seed("model_routing.commit", json!({
        "owner_user_id":1,"tenant_id":"","expected_revision":0,"updated_at":1.0,
        "document":{
            "contract_version":"tofu.model-routing/v2","revision":1,
            "creators":[],"models":[],"offerings":[],"deployments":[],
                    "credentials":[
                        {"credential_id":"retired","provider_access_id":"adapter-a","secret_reference":"retired-secret"},
                        {"credential_id":"also-shared","provider_access_id":"adapter-a","secret_reference":"shared-secret"},
                        {"credential_id":"neighbor","provider_access_id":"adapter-b","secret_reference":"shared-secret"}
                    ],
            "providers":[{"provider_id":"adapter_adapter-","name":"Adapter","scope":"owner","brand":"adapter"}],
            "provider_accesses":[
                {"provider_id":"adapter_adapter-","provider_access_id":"adapter-a","enabled":true},
                {"provider_id":"adapter_adapter-","provider_access_id":"adapter-b","enabled":true}
            ],
            "connections":[
                {"provider_access_id":"adapter-a","connection_id":"a","adapter":{"agent_id":node}},
                {"provider_access_id":"adapter-b","connection_id":"b","adapter":{"agent_id":"adapter-neighbor"}}
            ]
        }
    }), "adapter-stop-catalog-fixture");
    assert_eq!(revision["revision"], 1);

    let token = paired["data"]["token"].as_str().unwrap();
    let poll = |results| {
        let frame = json!({
            "agent":{"agent_id":node,"protocol_version":3,"execution_slots":1,
                "capabilities":{"egress":true},"active_command_ids":[]},
            "results":results,"streams":[],
        });
        json_response(&desktop_frame(server.address, token, frame), 200)
    };
    assert_eq!(poll(json!([]))["commands"], json!([]));
    let address = server.address;
    let stop = thread::spawn(move || {
        request_with_body(
            address,
            "POST",
            "/api/v4/adapter/stop",
            None,
            r#"{"agent_id":"adapter-node"}"#,
        )
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let command = loop {
        let response = poll(json!([]));
        if let Some(command) = response["commands"]
            .as_array()
            .and_then(|commands| commands.first())
        {
            break command.clone();
        }
        assert!(
            !stop.is_finished(),
            "adapter stop finished before reaching the node"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "adapter stop did not reach the node"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(command["type"], "adapter_stop");
    poll(json!([{"id":command["id"],"error":null,"result":{
        "installed":true,"running":false,"active":false,
    }}]));
    let stopped = json_response(&stop.join().unwrap(), 200);
    assert_eq!(stopped["data"]["running"], false);

    let after = sidecar.query_fixture(
        "model_routing.get",
        json!({"owner_user_id":1,"tenant_id":""}),
    );
    assert_eq!(after["revision"], 2);
    assert_eq!(
        after["document"]["provider_accesses"][0]["provider_access_id"],
        "adapter-b"
    );
    assert_eq!(
        after["document"]["provider_accesses"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        after["document"]["connections"][0]["adapter"]["agent_id"],
        "adapter-neighbor"
    );
    let secret = |reference| {
        sidecar.query_fixture(
            "model_routing.secret.get",
            json!({
                "owner_user_id":1,"tenant_id":"","secret_reference":reference,
            }),
        )
    };
    assert!(secret("retired-secret").is_null());
    assert_eq!(secret("shared-secret")["secret_reference"], "shared-secret");
}

fn verify_paired_revocation(
    server: &RunningServer,
    before_revoke: impl Fn(&str, &str, &str),
    read_record: impl Fn(&str, &str) -> Value,
) {
    let pair_code = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/v4/desktop/pair-code",
            None,
            "{}",
        ),
        201,
    );
    let node = "revoke-fixture";
    let paired = json_response(
        &request_with_body(
            server.address,
            "POST",
            "/api/desktop/pair",
            None,
            &json!({"code":pair_code["data"]["code"],"node_id":node,"name":"Revoke fixture"})
                .to_string(),
        ),
        201,
    );
    json_response(
        &request_with_body(
            server.address,
            "POST",
            &format!("/api/v4/desktop/nodes/{node}/confirm"),
            None,
            "{}",
        ),
        200,
    );
    let key = paired["data"]["id"].as_str().unwrap();
    let token = paired["data"]["token"].as_str().unwrap();
    let node_key = format!("1:{node}");
    let credential_key = format!("1:{key}");
    assert_eq!(
        read_record("desktop.node.v1", &node_key)["value"]["credentialId"],
        key
    );
    assert_eq!(
        read_record("desktop.node.credential.v1", &credential_key)["value"]["nodeId"],
        node
    );
    assert_eq!(
        json_response(&desktop_poll(server.address, token, node), 200)["protocol_version"],
        3
    );
    before_revoke(key, token, node);
    assert_eq!(
        json_response(
            &request(
                server.address,
                "DELETE",
                &format!("/api/v4/desktop/token/{key}")
            ),
            200,
        )["data"],
        json!({"revoked":key,"disconnected":[node]}),
    );
    json_response(&desktop_poll(server.address, token, node), 401);
    assert!(
        read_record("desktop.node.v1", &node_key).is_null(),
        "revoked node is still registered"
    );
    assert!(
        read_record("desktop.node.credential.v1", &credential_key).is_null(),
        "revoked credential is still bound"
    );
}

fn desktop_poll(address: SocketAddr, token: &str, node: &str) -> String {
    desktop_frame(
        address,
        token,
        json!({"agent":{"agent_id":node,"protocol_version":3,
        "execution_slots":0,"active_command_ids":[]},"results":[],"streams":[]}),
    )
}

fn desktop_frame(address: SocketAddr, token: &str, frame: Value) -> String {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let frame = frame.to_string();
    write!(
        stream,
        "POST /api/desktop/poll HTTP/1.1\r\nHost: test\r\nX-Bridge-Secret: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{frame}",
        frame.len()
    ).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}
