//! Public automation reads over both physical storage authorities.
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PROJECTS: &str = "/api/v4/automations/projects";
const DEFINITIONS: &str = "/api/v4/automations/definitions";

fn prefix(owner: u64) -> String {
    let tenant = format!("{:x}", Sha256::digest(b""));
    format!("{owner}:{}:", &tenant[..32])
}

#[test]
fn sqlite_lists_owned_automation_projects_and_definitions() {
    let root = scratch("sqlite-automation-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = root.join("storage-connection.json");
    let foreign = verify(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, operation, payload, id| sidecar.seed(operation, payload, id),
    );
    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    let foreign_key = format!("{}{foreign}", prefix(2));
    let namespace = "automation.targets.v1";
    for (operation, payload) in [
        (
            "record.get",
            json!({"namespace":namespace, "user_id":1, "automation_tenant":"", "key":foreign_key}),
        ),
        (
            "record.list",
            json!({"namespace":namespace, "user_id":1, "automation_tenant":"", "prefix":prefix(2)}),
        ),
        (
            "record.list",
            json!({"namespace":namespace, "user_id":1, "automation_tenant":"", "prefix":prefix(1), "after_key":foreign_key}),
        ),
        (
            "record.list",
            json!({"namespace":namespace, "user_id":1, "automation_tenant":"", "prefix":prefix(1), "before_key":foreign_key}),
        ),
        (
            "record.list",
            json!({"namespace":namespace, "user_id":1, "prefix":prefix(1), "automation_tenant":"foreign"}),
        ),
    ] {
        let error = storage
            .query(operation, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{operation} {payload}");
    }
}

#[test]
fn tofudb_lists_owned_automation_projects_and_definitions() {
    let root = scratch("tofudb-automation-reads");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authorities = [1, 2].map(|owner| authority_with_owner(Some(database.clone()), owner));
    let clients = std::array::from_fn::<_, 2, _>(|index| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            authorities[index].port,
            TOKEN.as_bytes(),
            index as u64 + 1,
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
        |owner, operation, payload, id| {
            clients[owner as usize - 1]
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
    );
}

fn verify(
    root: PathBuf,
    connection: Value,
    mut seed: impl FnMut(u64, &str, Value, &str) -> Value,
) -> String {
    let mut seed_project = |owner, label| {
        let folder = root.join(label);
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        let folder = folder.to_str().unwrap();
        let id = format!("project_{:x}", Sha256::digest(folder));
        let row = seed(
            owner,
            "automation.project.update",
            json!({
                "user_id":owner, "tenant_id":"", "project_key":format!("{}{id}", prefix(owner)),
                "expected_version":0, "request_id":label, "actor_subject_id":format!("user:{owner}"),
                "root":folder, "label":label, "active":false, "now_ms":100,
            }),
            label,
        );
        assert_eq!(row["value"]["id"], id);
        id
    };
    let mut owned = [
        seed_project(1, "first-project"),
        seed_project(1, "second-project"),
    ];
    owned.sort();
    let foreign = seed_project(2, "foreign-project");
    // Drafts exercise management reads without publishing a trigger.
    for (owner, id) in [(1, "owner-definition"), (2, "foreign-definition")] {
        let row = seed(
            owner,
            "record.put",
            json!({
                "namespace":"automation.definitions.v1", "key":format!("{}{id}", prefix(owner)),
                "user_id":owner, "automation_tenant":"", "expected_version":0,
                "value":{
                    "id":id, "ownerId":owner, "tenantId":null,
                    "definition":{"id":id,"enabled":false},
                    "compiled":{"digest":format!("{:x}", Sha256::digest(id))},
                    "updatedAt":100,
                },
            }),
            id,
        );
        assert_eq!(row["version"], 1);
    }
    let server = start_server_at_connection(root, connection, |_, _| {});
    let fetch = |path: &str, status| {
        let body = knowledge_batch_upload::json_response(&get(server.address, path), status);
        if status == 200 {
            body["data"].clone()
        } else {
            body
        }
    };
    let first = fetch(&format!("{PROJECTS}?limit=1"), 200);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["id"], owned[0]);
    assert_eq!(first["nextCursor"], owned[0]);
    let second = fetch(&format!("{PROJECTS}?after={}", owned[0]), 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["id"], owned[1]);
    assert_eq!(
        fetch(&format!("{PROJECTS}/{}", owned[0]), 200),
        first["items"][0]
    );
    fetch(&format!("{PROJECTS}/{foreign}"), 404);

    let definitions = fetch(DEFINITIONS, 200);
    let drafts = definitions["items"].as_array().unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0]["id"], "owner-definition");
    assert_eq!(drafts[0]["status"], "draft");
    assert_eq!(drafts[0]["revision"], 1);
    assert_eq!(
        fetch(&format!("{DEFINITIONS}/owner-definition"), 200),
        drafts[0]
    );
    fetch(&format!("{DEFINITIONS}/foreign-definition"), 404);
    fetch(&format!("{DEFINITIONS}/missing-definition"), 404);
    foreign
}
