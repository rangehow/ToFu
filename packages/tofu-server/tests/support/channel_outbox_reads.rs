//! Public outbox and audit list reads through the selected storage authority.

use super::{knowledge_batch_upload::json_response, *};

const THREAD: &str = "github:fixture/retained#12";
const ACTIVE: &str = "ob20000000000000000000000000000000";
const SENT: &str = "ob10000000000000000000000000000000";
const FOREIGN: &str = "ob30000000000000000000000000000000";

#[test]
fn sqlite_reads_owned_channel_outbox_and_audit_indexes() {
    let root = scratch("sqlite-channel-outbox-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    seed_records(1, |row, receipt| {
        sidecar.seed("record.put", row, receipt);
    });
    seed_records(2, |row, receipt| {
        sidecar.seed("record.put", row, receipt);
    });
    verify(root, connection);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_reads_owned_channel_outbox_and_audit_indexes() {
    let root = scratch("tofudb-channel-outbox-reads");
    let config = |daemon: &RunningServer, owner| {
        json!({"host":"127.0.0.1","port":daemon.address.port(),"token":TOKEN,
            "ownerId":owner,"tenantId":1})
    };
    {
        let foreign = start_native_authority_for_owner(&root, 2, false);
        let client = swarm_dispatch::connect_authority(&root, &config(&foreign, 2));
        seed_records(2, |row, receipt| {
            client
                .command("record.put", row.as_object(), Some(receipt), None)
                .unwrap();
        });
    }
    let owner = serve_native_authority_for_owner(&root, 1, false);
    let connection = config(&owner, 1);
    let client = swarm_dispatch::connect_authority(&root, &connection);
    seed_records(1, |row, receipt| {
        client
            .command("record.put", row.as_object(), Some(receipt), None)
            .unwrap();
    });
    verify(root, connection);
}

fn seed_records(owner: u64, seed: impl Fn(Value, &str)) {
    let put = |key: String, value| {
        let key = format!("u{owner}/{key}");
        seed(
            json!({"namespace":"channels.v1","user_id":owner,"key":key,
            "expected_version":0,"value":value}),
            &key,
        );
    };
    put(
        format!("thread/{THREAD}"),
        json!({"key":THREAD,"title":format!("Owner {owner} project"),"subscribers":[]}),
    );
    let ids: &[(&str, u64, &str)] = if owner == 1 {
        &[(ACTIVE, 2, "draft"), (SENT, 1, "sent")]
    } else {
        &[(FOREIGN, 3, "draft")]
    };
    for &(id, created, state) in ids {
        put(
            format!("outbox/{id}"),
            json!({"id":id,"thread":THREAD,"text":"Retained channel activity",
                "state":state,"createdAtMs":created,"updatedAtMs":created}),
        );
        put(
            format!("audit/github/{created:020}-{id}"),
            json!({"itemId":id}),
        );
        if state == "draft" {
            put(
                format!("outbox-active/{THREAD}/{created:020}-{id}"),
                json!({"itemId":id}),
            );
        }
    }
}

fn verify(root: PathBuf, connection: Value) {
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    for page in [
        "/api/v4/channels/outbox",
        "/api/v4/channels/outbox?channel=github",
    ] {
        let outbox = json_response(&get(server.address, page), 200);
        let items = outbox["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{outbox}");
        assert_eq!(items[0]["id"], ACTIVE);
        assert_eq!(items[0]["threadTitle"], "Owner 1 project");
    }
    let audit = json_response(
        &get(server.address, "/api/v4/channels/audit?channel=github"),
        200,
    );
    let items = audit["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{audit}");
    assert_eq!(items[0]["id"], ACTIVE);
    assert_eq!(items[1]["id"], SENT);
    let cursor = format!(
        "/api/v4/channels/audit?channel=github&before={:020}-{ACTIVE}",
        2
    );
    let older = json_response(&get(server.address, &cursor), 200);
    let items = older["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{older}");
    assert_eq!(items[0]["id"], SENT);
    assert_eq!(items[0]["threadTitle"], "Owner 1 project");
}
