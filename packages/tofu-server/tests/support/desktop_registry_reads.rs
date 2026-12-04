//! SQLite device reads through the composed server and owner-scoped SQL client.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{read_connection_file, StorageV2Client};

#[test]
fn desktop_registry_reads_return_only_the_configured_sqlite_owner() {
    let root = scratch("desktop-registry-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    for owner in [1, 2] {
        let node = format!("fixture-{owner}");
        let credential = format!("bridge-{owner}");
        sidecar.seed(
            "credential.create",
            json!({
                "owner_user_id":owner,"credential_id":credential,"name":credential,"prefix":"test",
                "secret_hash":format!("{owner:064x}"),"scopes":["agents:bridge"],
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
    ] {
        assert_eq!(
            query(operation, payload).unwrap_err().code,
            "database_forbidden"
        );
    }
}
