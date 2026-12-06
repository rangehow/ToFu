//! Replace an available Project Router at the observed revision and retain its history.

use super::knowledge_batch_upload::json_response;
#[cfg(target_os = "linux")]
use super::swarm_dispatch::connect_authority;
use super::*;

const CREATE: &str = "/api/v4/project/coordination/create";
const OLD: &str = "original-project-router";
const FOLDER: &str = "router-replacement-folder";
const HISTORY: &str = "The original Router transcript stays with its conversation.";

#[test]
fn sqlite_replaces_the_available_project_router() {
    let root = scratch("sqlite-router-replacement");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    verify_replacement(&root, connection, |operation, payload, id| {
        sidecar.seed(operation, payload, id);
    });
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires the standalone TofuDB authority"]
fn tofudb_replaces_the_available_project_router() {
    let root = scratch("tofudb-router-replacement");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let client = connect_authority(&root, &connection);
    verify_replacement(&root, connection, |operation, payload, id| {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap();
    });
}

fn verify_replacement(root: &Path, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let project = root.join("registered-project");
    std::fs::create_dir(&project).unwrap();
    let project_path = project.to_str().unwrap();
    let key = tofu_project::dispatch_repo_ext::seg_key(project_path);
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("folders.json"),
        json!([{
            "id":FOLDER,"ownerUserId":1,"name":"Project","projectPath":project,
            "projectPaths":[project],"revision":1,
        }])
        .to_string(),
    )
    .unwrap();
    seed(
        "conversation.create",
        json!({
            "user_id":1,"conv_id":OLD,"title":"Original Router",
            "settings":{"projectPath":project,"folderId":FOLDER},
        }),
        "fixture-original-router",
    );
    let turn_id = "original-router-history";
    seed(
        "turn.append_settled",
        json!({
            "user_id":1,"conversation_id":OLD,"command_id":turn_id,"turn_id":turn_id,
            "actor":"assistant","projection":{"content":HISTORY},
        }),
        turn_id,
    );
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","user_id":1,
            "key":format!("1:{key}"),"expected_version":0,
            "value":{"user_id":1,"projectPath":project,"conversationId":OLD},
        }),
        "fixture-current-router-binding",
    );

    let binding_path = format!("/api/v4/project/coordination?path={project_path}");
    let get_binding = |server: &RunningServer| {
        json_response(&get(server.address, &binding_path), 200)["data"].clone()
    };
    let get_conversation = |server: &RunningServer, id| {
        json_response(
            &get(server.address, &format!("/api/v4/conversations/{id}")),
            200,
        )["data"]
            .clone()
    };
    let inventory = |server: &RunningServer| {
        let path = format!("/api/v4/conversations?folderId={FOLDER}");
        let response = json_response(&get(server.address, &path), 200);
        response["data"]["items"].as_array().unwrap().len()
    };
    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let binding = get_binding(&server);
    assert_eq!(binding["availability"], "available");
    assert_eq!(binding["conversationId"], OLD);
    let revision = binding["revision"].as_u64().unwrap();
    let original = get_conversation(&server, OLD);
    assert_eq!(original["messages"][0]["content"], HISTORY);
    let before = inventory(&server);
    assert_eq!(before, 1);

    let refused = replace(&server, project_path, revision + 1, "future-revision", 409);
    assert_eq!(refused["status"], 409);
    assert_eq!(inventory(&server), before);
    let next = replace(&server, project_path, revision, "replace-router", 200)["data"].clone();
    assert_eq!(next["revision"], revision + 1);
    assert_eq!(next["availability"], "available");
    let fresh = next["conversationId"].as_str().unwrap();
    assert_ne!(fresh, OLD);
    assert_eq!(get_binding(&server), next);
    assert_eq!(inventory(&server), before + 1);
    let new_conversation = get_conversation(&server, fresh);
    assert_eq!(new_conversation["messages"], json!([]));
    assert_eq!(
        new_conversation["settings"],
        json!({"projectPath":project,"folderId":FOLDER})
    );
    assert_eq!(get_conversation(&server, OLD), original);

    let replay = replace(&server, project_path, revision, "replace-router", 200);
    assert_eq!(replay["data"], next);
    assert_eq!(inventory(&server), before + 1);
    let latest = replace(&server, project_path, revision + 1, "replace-again", 200)["data"].clone();
    assert_eq!(latest["revision"], revision + 2);
    let replay = replace(&server, project_path, revision, "replace-router", 200);
    assert_eq!(replay["data"], latest);
    assert_eq!(inventory(&server), before + 2);
    drop(server);

    let restarted = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    assert_eq!(get_binding(&restarted), latest);
    let replay = replace(&restarted, project_path, revision, "replace-router", 200);
    assert_eq!(replay["data"], latest);
    assert_eq!(get_conversation(&restarted, OLD), original);
    assert_eq!(get_conversation(&restarted, fresh), new_conversation);
    assert_eq!(inventory(&restarted), before + 2);
}

fn replace(server: &RunningServer, project: &str, revision: u64, key: &str, status: u16) -> Value {
    let body = json!({"path":project,"folderId":FOLDER,"expectedRevision":revision}).to_string();
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    write!(
        stream,
        "POST {CREATE} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\nIdempotency-Key: {key}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    json_response(&response, status)
}
