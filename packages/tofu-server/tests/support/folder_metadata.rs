//! Browser-style edits retain the existing project links on either server authority.

use super::knowledge_batch_upload::json_response;
use super::*;

const FOLDERS: &str = "/api/v4/folders";
const FOLDER: &str = "/api/v4/folders/linked-project";

#[test]
fn sqlite_renames_linked_folder_with_unchanged_links() {
    let root = scratch("folder-metadata-sqlite");
    let authority = manual_compaction_sql::Sidecar::start(&root);
    verify_update(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
    );
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_renames_linked_folder_with_unchanged_links() {
    let root = scratch("folder-metadata-tofudb");
    let authority = start_native_authority(&root, false);
    verify_update(
        &root,
        json!({
            "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
            "ownerId":1,"tenantId":1,
        }),
    );
}

fn verify_update(root: &Path, connection: Value) {
    let primary = root.join("primary");
    let reference = root.join("reference");
    let archive = root.join("archive");
    for path in [&primary, &reference, &archive] {
        std::fs::create_dir(path).unwrap();
    }
    let original = json!({
        "id":"linked-project","ownerUserId":1,"name":"Original","color":"#246",
        "projectPath":primary,"projectPaths":[primary,reference,archive],
        "readOnlyPaths":[archive,reference],
        "revision":3,
    });
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("folders.json"), json!([original]).to_string()).unwrap();

    let read = |server: &RunningServer| {
        json_response(&get(server.address, FOLDERS), 200)["data"]["items"][0].clone()
    };
    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let before = read(&server);
    assert_eq!(before["name"], "Original");
    assert_eq!(before["revision"], 3);
    let edit = json!({
        "name":"Renamed","color":"#357","projectPaths":[primary,reference,archive],
        "readOnlyPaths":[reference,archive],"expectedRevision":3,
    });
    let request = |edit: &Value, status| {
        json_response(
            &request_with_body(server.address, "PUT", FOLDER, None, &edit.to_string()),
            status,
        )
    };
    let mut expected = before;
    expected["name"] = json!("Renamed");
    expected["color"] = json!("#357");
    expected["revision"] = json!(4);
    assert_eq!(request(&edit, 200)["data"], expected);
    assert_eq!(request(&edit, 409)["status"], 409);
    drop(server);

    let restarted = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    assert_eq!(read(&restarted), expected);
}
