//! Browser-style edits retain the existing project links on either server authority.

use super::knowledge_batch_upload::json_response;
#[cfg(target_os = "linux")]
use super::swarm_dispatch::connect_authority;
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

#[test]
#[cfg(unix)]
fn sqlite_creates_folder_for_registered_project() {
    let root = scratch("folder-create-project-sqlite");
    let authority = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":authority.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify_registered_creation(&root, connection, |op, payload, id| {
        authority.seed(op, payload, id);
    });
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_creates_folder_for_registered_project() {
    let root = scratch("folder-create-project-tofudb");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let client = connect_authority(&root, &connection);
    verify_registered_creation(&root, connection, |op, payload, id| {
        client
            .command(op, payload.as_object(), Some(id), None)
            .unwrap();
    });
}

#[cfg(unix)]
fn verify_registered_creation(root: &Path, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let project = root.join("registered");
    let unregistered = root.join("unregistered");
    for directory in [&project, &unregistered] {
        std::fs::create_dir(directory).unwrap();
    }
    let project_path = project.to_str().unwrap();
    let router = "existing-project-router";
    seed(
        "conversation.create",
        json!({"conv_id":router,"user_id":1,"settings":{"projectPath":project}}),
        "fixture-registered-project-router",
    );
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","user_id":1,
            "key":format!("1:{}", tofu_project::dispatch_repo_ext::seg_key(project_path)),
            "expected_version":0,
            "value":{"user_id":1,"projectPath":project,"conversationId":router},
        }),
        "fixture-registered-project-binding",
    );
    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let binding_path = format!("/api/v4/project/coordination?path={project_path}");
    let binding = |server: &RunningServer| {
        json_response(&get(server.address, &binding_path), 200)["data"].clone()
    };
    let before = binding(&server);
    assert_eq!(before["availability"], "available");
    assert_eq!(before["conversationId"], router);
    let create = |paths: &[&Path], read_only: &[&Path], status| {
        let payload = json!({
            "name":"Pinned project","color":"#357","projectPaths":paths,"readOnlyPaths":read_only,
        });
        json_response(
            &request_with_body(server.address, "POST", FOLDERS, None, &payload.to_string()),
            status,
        )
    };
    let created = create(&[&project], &[&project], 201)["data"].clone();
    assert!(created["id"].as_str().unwrap().starts_with("f_"));
    assert_eq!(created["name"], "Pinned project");
    assert_eq!(created["color"], "#357");
    assert_eq!(created["projectPaths"], json!([project]));
    assert_eq!(created["projectPath"], json!(project));
    assert_eq!(created["readOnlyPaths"], json!([project]));
    assert_eq!(created["revision"], 1);
    assert_eq!(binding(&server), before);
    // A preset may name any owner project root; the Router provisions that
    // root separately, so folder creation never waits for a coordination
    // binding and an unregistered root is stored natively.
    let unregistered_folder = create(&[&unregistered], &[], 201)["data"].clone();
    assert_eq!(unregistered_folder["projectPath"], json!(unregistered));
    assert_eq!(unregistered_folder["readOnlyPaths"], json!([]));
    assert_eq!(binding(&server), before);
    let multi = create(&[&project, &unregistered], &[], 201)["data"].clone();
    assert_eq!(multi["projectPath"], json!(project));
    assert_eq!(multi["projectPaths"], json!([project, unregistered]));
    assert_eq!(binding(&server), before);
    drop(server);

    let restarted = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    let folders = json_response(&get(restarted.address, FOLDERS), 200);
    assert_eq!(
        folders["data"]["items"],
        json!([created, unregistered_folder, multi])
    );
    assert_eq!(binding(&restarted), before);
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
