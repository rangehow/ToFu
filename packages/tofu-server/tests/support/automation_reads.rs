//! Public automation reads over the real SQLite sidecar with owned and foreign rows.
use super::*;
use sha2::{Digest, Sha256};

#[test]
fn sqlite_lists_owned_automation_projects_and_reads_their_details() {
    let root = scratch("sqlite-automation-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let tenant = format!("{:x}", Sha256::digest(b""));
    let prefix = |owner| format!("{owner}:{}:", &tenant[..32]);
    let seed = |owner, label| {
        let folder = root.join(label);
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.canonicalize().unwrap();
        let folder = folder.to_str().unwrap();
        let id = format!("project_{:x}", Sha256::digest(folder));
        let row = sidecar.seed(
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
    let mut owned = [seed(1, "first-project"), seed(1, "second-project")];
    owned.sort();
    let foreign = seed(2, "foreign-project");
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let fetch = |path: &str, status| {
        let body = knowledge_batch_upload::json_response(&get(server.address, path), status);
        if status == 200 {
            body["data"].clone()
        } else {
            body
        }
    };
    let projects = "/api/v4/automations/projects";
    let first = fetch(&format!("{projects}?limit=1"), 200);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["id"], owned[0]);
    assert_eq!(first["nextCursor"], owned[0]);
    let second = fetch(&format!("{projects}?after={}", owned[0]), 200);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["id"], owned[1]);
    assert_eq!(
        fetch(&format!("{projects}/{}", owned[0]), 200),
        first["items"][0]
    );
    fetch(&format!("{projects}/{foreign}"), 404);
    let definitions = "/api/v4/automations/definitions";
    assert_eq!(fetch(definitions, 200)["items"], json!([]));
    fetch(&format!("{definitions}/missing-definition"), 404);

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
