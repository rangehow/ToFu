//! Saved desktop wait visibility through the composed HTTP server and physical storage.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_contracts::desktop_device_waits::{PENDING, WAITS};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const LIST: &str = "/api/v4/desktop/device-waits";
const OWNER_PENDING: &str = "01-owner-pending";
const OWNER_CLOSED: &str = "02-owner-closed";
const FOREIGN_PENDING: &str = "00-foreign-pending";
const DEVICE_KEY: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn desktop_device_wait_list_scopes_pending_and_closed_sqlite_rows() {
    let root = scratch("sqlite-desktop-device-waits");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root.clone(),
        json!({"backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
            "port":sidecar.authority.port,"token":TOKEN,"ownerId":1}),
        |_, payload, id| sidecar.seed("record.put", payload, id),
    );
    let observed = sidecar.authority.seen.lock().unwrap();
    let lists = observed.iter().filter(|(name, _)| name == "record.list");
    let mut namespaces = std::collections::BTreeSet::new();
    for (_, payload) in lists {
        if let Some(namespace) =
            tofu_contracts::desktop_device_waits::namespace(payload.as_object().unwrap())
        {
            assert_eq!(payload["prefix"], "1:");
            assert_eq!(payload["owner_user_id"], 1);
            assert_eq!(
                payload[tofu_contracts::desktop_device_waits::NATIVE_SCOPE],
                true
            );
            namespaces.insert(namespace);
        }
    }
    assert_eq!(
        namespaces,
        std::collections::BTreeSet::from([PENDING, WAITS])
    );
}

#[test]
fn desktop_device_wait_list_scopes_pending_and_closed_tofudb_rows() {
    let root = scratch("tofudb-desktop-device-waits");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authorities = [1, 2].map(|owner| authority_with_owner(Some(database.clone()), owner));
    let clients = std::array::from_fn::<_, 2, _>(|index| {
        let owner = index as u64 + 1;
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            authorities[index].port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    });
    verify(
        root,
        json!({"host":"127.0.0.1","port":authorities[0].port,
            "token":TOKEN,"ownerId":1,"tenantId":1}),
        |owner, payload, id| {
            clients[owner as usize - 1]
                .command("record.put", payload.as_object(), Some(id), None)
                .unwrap()
        },
    );
}

fn verify(root: PathBuf, connection: Value, mut seed: impl FnMut(u64, Value, &str) -> Value) {
    // Seed durable historical records directly. Waiting and waking devices
    // are resident execution operations outside this read fixture.
    for (owner, id, closed) in [
        (1, OWNER_PENDING, false),
        (1, OWNER_CLOSED, true),
        (2, FOREIGN_PENDING, false),
    ] {
        let conversation = format!("conversation-{id}");
        let wait = json!({
            "version":1, "owner":owner, "waitId":id,
            "state":if closed {"cancelled"} else {"pending"},
            "conversationId":conversation,
            "device":{"key":DEVICE_KEY,"selector":"fixture offline device","agentId":null,"name":null},
            "reason":"A locally seeded wait",
            "wake":{"toolsConfig":{},"overrides":{}}, "source":{"taskId":"fixture","turnId":null},
            "createdAt":10, "delivery":null, "closedAt":closed.then_some(11),
            "closeReason":closed.then_some("owner_cancelled"),
        });
        let key = format!("{owner}:{id}");
        let receipt = seed(
            owner,
            json!({"namespace":WAITS,"key":key,"value":wait,"expected_version":0,"user_id":owner}),
            id,
        );
        assert_eq!(receipt["version"], 1);
        if !closed {
            let key = format!("{owner}:{DEVICE_KEY}:{conversation}");
            let pointer = json!({"version":1,"owner":owner,"waitId":id,
                "conversationId":conversation,"deviceKey":DEVICE_KEY});
            let receipt = seed(
                owner,
                json!({"namespace":PENDING,"key":key,"value":pointer,
                    "expected_version":0,"user_id":owner}),
                &format!("pointer-{id}"),
            );
            assert_eq!(receipt["version"], 1);
        }
    }

    let server = start_server_at_connection(root, connection, |_, _| {});
    let pending = page(&get(server.address, LIST));
    assert_eq!(
        pending,
        page(&get(server.address, &format!("{LIST}?includeClosed=false")))
    );
    assert_eq!(wait_ids(&pending), [OWNER_PENDING]);
    assert_eq!(pending["waits"][0]["state"], "pending");
    assert_eq!(pending["nextCursor"], Value::Null);

    let history_path = format!("{LIST}?includeClosed=true");
    let history_get = get(server.address, &history_path);
    let history = page(&history_get);
    assert_eq!(wait_ids(&history), [OWNER_PENDING, OWNER_CLOSED]);
    assert_eq!(history["waits"][1]["state"], "cancelled");
    assert_eq!(history["waits"][1]["closedAt"], 11);
    assert_eq!(history["waits"][1]["closeReason"], "owner_cancelled");
    assert_eq!(history["nextCursor"], Value::Null);
    for field in ["owner", "wake", "source"] {
        assert!(history["waits"][0].get(field).is_none());
    }
    assert!(history["waits"][0]["device"].get("key").is_none());
    assert_eq!(
        wait_ids(&page(&get(
            server.address,
            &format!("{history_path}&cursor={OWNER_PENDING}")
        ))),
        [OWNER_CLOSED]
    );
    let head = request(server.address, "HEAD", &history_path);
    let (headers, body) = head.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(body.is_empty(), "{head}");
    assert_eq!(header(headers, "etag"), header(&history_get, "etag"));
}

fn page(response: &str) -> Value {
    json_response(response, 200)["data"].clone()
}

fn wait_ids(page: &Value) -> Vec<&str> {
    page["waits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|wait| wait["waitId"].as_str().unwrap())
        .collect()
}

fn header<'a>(response: &'a str, name: &str) -> &'a str {
    response
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then(|| value.trim()))
        .unwrap()
}
