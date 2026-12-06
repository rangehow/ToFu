//! The Router can finish an initial owned binding after an interrupted provision.

use super::{knowledge_batch_upload::json_response, *};
use sha2::{Digest, Sha256};

const CREATE: &str = "/api/v4/project/coordination/create";

#[test]
fn sqlite_initial_project_router_binding() {
    let root = scratch("sqlite-initial-project-router-binding");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "host": "127.0.0.1", "port": sidecar.authority.port, "token": TOKEN,
        "backend": "sqlite", "protocol": "storage.v1", "ownerId": 1,
    });
    verify(&root, connection, |payload| {
        sidecar.seed("conversation.create", payload, "interrupted-router-fixture");
    });
}

#[test]
fn tofudb_initial_project_router_binding() {
    let root = scratch("tofudb-initial-project-router-binding");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection = json!({
        "host": "127.0.0.1", "port": authority.port, "token": TOKEN, "ownerId": 1, "tenantId": 1,
    });
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(&root, connection, |payload| {
        client
            .command(
                "conversation.create",
                payload.as_object(),
                Some("interrupted-router-fixture"),
                None,
            )
            .unwrap();
    });
}

fn verify(root: &Path, connection: Value, seed_interrupted_conversation: impl FnOnce(Value)) {
    let projects = [root.join("fresh"), root.join("interrupted")];
    for project in &projects {
        std::fs::create_dir(project).unwrap();
    }
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("folders.json"),
        json!([{
            "id": "owned", "ownerUserId": 1, "name": "Owned projects", "projectPath": projects[0],
            "projectPaths": projects, "readOnlyPaths": [], "revision": 1,
        }])
        .to_string(),
    )
    .unwrap();

    let interrupted = projects[1].to_str().unwrap();
    let key = format!("1:{:x}", Sha256::digest(interrupted.as_bytes()));
    let marker = format!(
        "{:x}",
        Sha256::digest(format!("{key}\0{}\0route-to-project", 0).as_bytes())
    );
    let marker = &marker[..32];
    let conversation_id = format!("coordinator-{marker}");
    seed_interrupted_conversation(json!({
        "conv_id": conversation_id, "user_id": 1, "title": "Project Router",
        "settings": {"folderId": "owned", "projectPath": interrupted, "_coordinatorProvision": marker},
    }));

    let server = start_server_at_connection(root.to_owned(), connection.clone(), |_, _| {});
    let mut snapshots = Vec::new();
    for (index, project) in projects.iter().enumerate() {
        let project = project.to_str().unwrap();
        let previous = load(&server, project);
        assert_ne!(previous["availability"], "available");
        assert_eq!(previous["revision"], 0);
        let saved = create(&server, project);
        assert_eq!(saved["availability"], "available");
        assert_eq!(saved["projectPath"], project);
        assert_eq!(saved["revision"], 1);
        if index == 1 {
            assert_eq!(saved["conversationId"], conversation_id);
        }
        assert_eq!(create(&server, project), saved);
        snapshots.push(saved);
    }
    drop(server);

    let reopened = start_server_at_connection(root.to_owned(), connection, |_, _| {});
    for (project, expected) in projects.iter().zip(snapshots) {
        assert_eq!(load(&reopened, project.to_str().unwrap()), expected);
    }
}

fn load(server: &RunningServer, project: &str) -> Value {
    let path = format!("/api/v4/project/coordination?path={project}");
    json_response(&get(server.address, &path), 200)["data"].clone()
}

fn create(server: &RunningServer, project: &str) -> Value {
    let body = json!({"path": project, "folderId": "owned", "expectedRevision": 0}).to_string();
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    write!(stream, "POST {CREATE} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nIdempotency-Key: register-router-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    json_response(&response, 200)["data"].clone()
}
