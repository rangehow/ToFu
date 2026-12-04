//! Authenticated native v3 manifest publication through the real storage client.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const MANIFEST: &str = "desktop.resource_manifest.v1";
const NODE: &str = "gpu-fixture";
const FOREIGN_NODE: &str = "gpu-foreign";
const BRIDGE: &str = "tofu_live_paired_fixture_manifest_key";
const UNRELATED: &str = "tofu_live_unrelated_fixture_manifest_key";
const READER: &str = "tofu_live_reader_fixture_manifest_key";

#[test]
fn sqlite_admits_manifest_and_delta_from_the_paired_v3_node() {
    let root = scratch("native-manifest-sql");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed(|operation, payload, id| {
        sidecar.seed(operation, payload, id);
    });
    seed_foreign(|operation, payload, id| {
        sidecar.seed(operation, payload, id);
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        true,
    );
}

#[test]
fn tofudb_admits_manifest_and_delta_from_the_paired_v3_node() {
    let root = scratch("native-manifest-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let foreign = authority_with_owner(Some(database), 2);
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        authority.port,
        TOKEN.as_bytes(),
        1,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed(|operation, payload, id| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap();
    });
    let foreign_client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        foreign.port,
        TOKEN.as_bytes(),
        2,
        Some(1),
    ))
    .unwrap();
    foreign_client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_foreign(|operation, payload, id| {
        foreign_client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap();
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        false,
    );
}

fn seed(command: impl Fn(&str, Value, &str)) {
    for (key, token, scope) in [
        ("paired-manifest", BRIDGE, "agents:bridge"),
        ("unrelated-manifest", UNRELATED, "agents:bridge"),
        ("resource-reader", READER, "capabilities"),
    ] {
        command(
            "credential.create",
            json!({"owner_user_id":1,"tenant_id":"","credential_id":key,
            "account_user_id":"","name":key,"prefix":"tofu_live_","scopes":[scope],
            "secret_hash":format!("{:x}", Sha256::digest(token.as_bytes())),
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0}),
            key,
        );
    }
    command(
        "record.put",
        json!({"namespace":"desktop.node.v1","key":format!("1:{NODE}"),
        "user_id":1,"expected_version":0,"value":{"version":1,"owner":1,"nodeId":NODE,
            "state":"active","credentialId":"paired-manifest","name":"Fixture GPU","platform":"linux"}}),
        "fixture-node",
    );
    command(
        "record.put",
        json!({"namespace":"resource_fabric_config","key":"1","user_id":1,
        "expected_version":0,"value":{"ssh_hosts":[{"node_id":"ssh-fixture","name":"Stored SSH",
             "online":false,"ssh":{"host":"fixture.invalid","port":22,"user":"fixture",
             "known_hosts":"/tmp/fixture-known-hosts","host_key_sha256":"SHA256:abcdefghijklmnop",
             "connect_timeout_s":15},"roots":[]}]}}),
        "fixture-config",
    );
}

fn seed_foreign(command: impl Fn(&str, Value, &str)) {
    let key = format!("2:{FOREIGN_NODE}");
    command(
        "record.put",
        json!({"namespace":"desktop.node.v1","key":key,
        "user_id":2,"expected_version":0,"value":{"version":1,"owner":2,"nodeId":FOREIGN_NODE,
        "state":"active","credentialId":"foreign-binding","name":"Foreign GPU","platform":"linux"}}),
        "foreign-node",
    );
    command(
        "record.put",
        json!({"namespace":MANIFEST,"key":key,"user_id":2,"expected_version":0,
        "value":{"credential_id":"foreign-binding","received_at_ms":1000,
        "manifest":{"schema":"tofu.node-manifest/v1","node":{"id":FOREIGN_NODE,"name":"Foreign GPU",
        "kind":"server","platform":"linux","architecture":"x86_64","boot_id":"foreign-boot"},
        "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native",
        "collected_at":1,"ttl_seconds":300}}}}),
        "foreign-manifest",
    );
}

fn verify(root: PathBuf, connection: Value, sqlite: bool) {
    let file = root.join("manifest-client.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_AUTH_MODE", "multi-user");
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let key = format!("1:{NODE}");
    let selected = |payload: Value| client.query("record.get", payload.as_object(), None, None);
    let record = || selected(json!({"namespace":MANIFEST,"key":key,"user_id":1})).unwrap();
    let frame = json!({"agent_id":NODE,"protocol_version":3,"execution_slots":0,
        "active_command_ids":[],"protocol_features":{"resource_manifest":1},
        "manifest":{"schema":"tofu.node-manifest/v1",
            "node":{"id":NODE,"name":"Fixture GPU","kind":"server","platform":"linux",
                "architecture":"x86_64","boot_id":"fixture-boot"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native",
                "collected_at":now,"ttl_seconds":300},
            "compute":{"cpu_cores":24,"accelerators":[]}}});
    poll(server.address, UNRELATED, &frame);
    assert_eq!(
        poll(server.address, BRIDGE, &frame)["manifest_resync_required"],
        false
    );
    let first = record();
    assert_eq!(first["version"], 1);
    assert_eq!(first["value"]["credential_id"], "paired-manifest");
    assert_eq!(first["value"]["manifest"]["inventory"]["generation"], 1);

    assert_eq!(
        poll(server.address, BRIDGE, &frame)["manifest_resync_required"],
        false
    );
    let after_repeat = record();
    assert_eq!(
        after_repeat["value"]["manifest"],
        first["value"]["manifest"]
    );

    let mut delta = frame.clone();
    delta.as_object_mut().unwrap().remove("manifest");
    delta["manifest_delta"] = json!({"schema":"tofu.node-manifest-delta/v1","node_id":NODE,"boot_id":"fixture-boot",
        "base_generation":1,"generation":2,"collected_at":now,"ttl_seconds":300,
        "dynamic_state":{"observed_at":now,"active_tasks":3}});
    assert_eq!(
        poll(server.address, BRIDGE, &delta)["manifest_resync_required"],
        false
    );
    let updated = record();
    assert_eq!(
        updated["version"],
        after_repeat["version"].as_u64().unwrap() + 1
    );
    assert_eq!(updated["value"]["manifest"]["inventory"]["generation"], 2);
    assert_eq!(
        updated["value"]["manifest"]["dynamic_state"]["active_tasks"],
        3
    );
    assert_eq!(
        poll(server.address, BRIDGE, &delta)["manifest_resync_required"],
        true
    );
    assert_eq!(record(), updated);

    let public = json_response(
        &request_with_token(server.address, "GET", "/api/v4/resources", Some(READER)),
        200,
    );
    let nodes = public["data"]["resource_center"]["nodes"]
        .as_array()
        .unwrap();
    let native = nodes.iter().find(|node| node["id"] == NODE).unwrap();
    assert_eq!(native["online"], true);
    assert_eq!(native["compute"]["cpu_cores"], 24);
    assert!(nodes.iter().any(|node| node["id"] == "ssh-fixture"));
    assert!(nodes.iter().all(|node| node["id"] != FOREIGN_NODE));
    assert!(public["data"].get("config").is_none());
    assert!(!public.to_string().contains(BRIDGE));

    let stale = json!({"namespace":MANIFEST,"key":key,"user_id":1,"expected_version":0,"value":updated["value"]});
    assert_eq!(
        client
            .command(
                "record.put",
                stale.as_object(),
                Some("stale-manifest-cas"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict"
    );
    let foreign =
        selected(json!({"namespace":MANIFEST,"key":format!("2:{FOREIGN_NODE}"),"user_id":2}));
    if sqlite {
        assert_eq!(foreign.unwrap_err().code, "database_forbidden");
        let mut wrong_node = stale.clone();
        wrong_node["expected_version"] = updated["version"].clone();
        wrong_node["value"]["manifest"]["node"]["id"] = json!(FOREIGN_NODE);
        assert_eq!(
            client
                .command(
                    "record.put",
                    wrong_node.as_object(),
                    Some("wrong-manifest-node"),
                    None
                )
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        assert_eq!(
            selected(json!({"namespace":MANIFEST,"key":key,"user_id":1,"tenant_id":"other"}))
                .unwrap_err()
                .code,
            "database_forbidden"
        );
        let read = |payload: Value| client.query("record.list", payload.as_object(), None, None);
        assert!(read(
            json!({"namespace":"resource_fabric.ssh_observation.v1","prefix":"2:",
            "user_id":1,"after_key":"","limit":64})
        )
        .is_err());
        assert!(read(
            json!({"namespace":"resource_fabric.ssh_observation.v1","prefix":"1:",
            "user_id":1,"after_key":"2:foreign","limit":64})
        )
        .is_err());
    } else {
        assert!(foreign.unwrap().is_null());
    }
}

fn poll(address: SocketAddr, token: &str, frame: &Value) -> Value {
    let body = json!({"agent":frame,"results":[],"streams":[]}).to_string();
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(socket, "POST /api/desktop/poll HTTP/1.1\r\nHost: test\r\nX-Bridge-Secret: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut raw = String::new();
    socket.read_to_string(&mut raw).unwrap();
    let response = json_response(&raw, 200);
    assert_eq!(response["protocol_version"], 3, "{response}");
    response
}
