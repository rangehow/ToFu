//! Read previously queued originals through an owner's live folder or coordination registration.

use super::{knowledge_batch_upload::json_response, *};
use sha2::{Digest, Sha256};

const OUTBOX: &str = "ob2314567890abcdef1234567890abcdef";
const BOUND_OUTBOX: &str = "ob3414567890abcdef1234567890abcdef";
const WORKER_OUTBOX: &str = "ob4514567890abcdef1234567890abcdef";
const CONVERSATION_OUTBOX: &str = "ob5614567890abcdef1234567890abcdef";
const IMAGE: &[u8] = include_bytes!("../fixtures/channel-baseline.jpg");

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_a_registered_workspace_original() {
    let root = scratch("sqlite-registered-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify(root, connection, |payload| {
        sidecar.seed("record.put", payload, OUTBOX);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_registered_workspace_original() {
    let root = scratch("tofudb-registered-outbox-original");
    let daemon = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),
        "token":TOKEN,"ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(root, connection, |payload| {
        client
            .command("record.put", payload.as_object(), Some(OUTBOX), None)
            .unwrap();
    });
}

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_a_coordination_bound_workspace_original() {
    let root = scratch("sqlite-bound-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    seed_project_binding(&root.join("foreign-project"), 2, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt);
    });
    verify_bound(root, connection, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_coordination_bound_workspace_original() {
    let root = scratch("tofudb-bound-outbox-original");
    let connection_for = |daemon: &RunningServer, owner| {
        json!({"host":"127.0.0.1","port":daemon.address.port(),"token":TOKEN,
            "ownerId":owner,"tenantId":1})
    };
    {
        let daemon = start_native_authority_for_owner(&root, 2, false);
        let client = swarm_dispatch::connect_authority(&root, &connection_for(&daemon, 2));
        seed_project_binding(&root.join("foreign-project"), 2, |op, payload, receipt| {
            client
                .command(op, payload.as_object(), Some(receipt), None)
                .unwrap();
        });
    }
    let daemon = serve_native_authority_for_owner(&root, 1, false);
    let connection = connection_for(&daemon, 1);
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_bound(root, connection, |op, payload, receipt| {
        client
            .command(op, payload.as_object(), Some(receipt), None)
            .unwrap();
    });
}

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_a_dispatched_worker_workspace_original() {
    let root = scratch("sqlite-worker-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify_worker(root, connection, false, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt)
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_dispatched_worker_workspace_original() {
    let root = scratch("tofudb-worker-outbox-original");
    let daemon = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_worker(root, connection, false, |op, payload, receipt| {
        client
            .command(op, payload.as_object(), Some(receipt), None)
            .unwrap()
    });
}

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_a_global_router_worker_original() {
    let root = scratch("sqlite-global-worker-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify_worker(root, connection, true, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt)
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_a_global_router_worker_original() {
    let root = scratch("tofudb-global-worker-outbox-original");
    let daemon = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),
        "token":TOKEN,"ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_worker(root, connection, true, |op, payload, receipt| {
        client
            .command(op, payload.as_object(), Some(receipt), None)
            .unwrap()
    });
}

#[cfg(unix)]
#[test]
fn sqlite_channel_downloads_an_owned_conversation_workspace_original() {
    let root = scratch("sqlite-conversation-outbox-original");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "ownerId":1,"backend":"sqlite","protocol":"storage.v1"});
    verify_conversation(root, connection, |op, payload, receipt| {
        sidecar.seed(op, payload, receipt);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_channel_downloads_an_owned_conversation_workspace_original() {
    let root = scratch("tofudb-conversation-outbox-original");
    let daemon = start_native_authority(&root, false);
    let connection = json!({"host":"127.0.0.1","port":daemon.address.port(),
        "token":TOKEN,"ownerId":1,"tenantId":1});
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify_conversation(root, connection, |op, payload, receipt| {
        client
            .command(op, payload.as_object(), Some(receipt), None)
            .unwrap();
    });
}

#[cfg(unix)]
fn binding(project: &Path, owner: u64, revision: u64, coordinator: &str) -> Value {
    use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;

    let project = project.to_str().unwrap();
    let digest = Sha256::digest(project.as_bytes());
    json!({"namespace":COORDINATION_BINDING_NAMESPACE,"user_id":owner,"key":format!("{owner}:{digest:x}"),
        "expected_version":revision,"value":{"user_id":owner,"projectPath":project,"conversationId":coordinator}})
}

#[cfg(unix)]
fn seed_project_binding(project: &Path, owner: u64, seed: impl Fn(&str, Value, &str)) {
    let coordinator = format!("workspace-outbox-coordinator-{owner}");
    seed(
        "conversation.create",
        json!({"user_id":owner,"conv_id":coordinator,"created_at":10,"updated_at":10,
            "settings":{"projectPath":project}}),
        &format!("workspace-bound-conversation-{owner}"),
    );
    seed(
        "record.put",
        binding(project, owner, 0, &coordinator),
        &format!("workspace-bound-project-{owner}"),
    );
}

#[cfg(unix)]
fn verify_bound(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let registered = root.join("bound-project");
    let (_, approved) = workspace_image(&registered);
    let (_, foreign) = workspace_image(&root.join("foreign-project"));
    seed_project_binding(&registered, 1, &seed);
    seed(
        "record.put",
        json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{BOUND_OUTBOX}"),
            "expected_version":0,
            "value":{"id":BOUND_OUTBOX,"attachments":[approved,foreign]},
        }),
        BOUND_OUTBOX,
    );
    assert!(!root.join("data/config/folders.json").exists());
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let projects = json_response(&get(server.address, "/api/v4/router/projects"), 200);
    let available = projects["data"]["projects"].as_array().unwrap();
    assert_eq!(available.len(), 1, "{projects}");
    assert_eq!(available[0]["projectPath"], json!(registered));
    assert_eq!(available[0]["availability"], "available");
    assert_eq!(available[0]["bindingRevision"], 1);
    let route = |index| format!("/api/v4/channels/outbox/{BOUND_OUTBOX}/attachments/{index}");
    verify_image(server.address, &route(0));
    let denied = json_response(&get(server.address, &route(1)), 409);
    assert_eq!(denied["code"], "attachment_project_unknown");

    seed(
        "record.put",
        binding(&registered, 1, 1, ""),
        "workspace-project-unbound",
    );
    let unbound = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(unbound["code"], "attachment_project_unknown");
}

#[cfg(unix)]
fn verify_worker(
    root: PathBuf,
    connection: Value,
    global_router: bool,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    let project = root.join(if global_router {
        "data/router/1"
    } else {
        "worker-parent-project"
    });
    let checkout = root.join("registered-worker-checkout");
    let coordinator = "workspace-outbox-coordinator-1";
    let assignment = "channel-outbox-worker";
    let task = "channel-worker-task";
    std::fs::create_dir_all(&project).unwrap();
    let (file, original) = workspace_image(&checkout);
    seed_project_binding(&project, 1, |op, payload, receipt| {
        seed(op, payload, receipt);
    });
    let recipient = "channel-worker-conversation";
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":recipient,"created_at":10,"updated_at":10,
            "settings":{"projectPath":project}}),
        "channel-worker-conversation",
    );
    let pair = seed(
        "turn.create_pair",
        json!({"user_id":1,"conversation_id":recipient,"command_id":"worker-outbox-pair",
            "input_projection":{"content":"Create the Worker image fixture."},
            "config":{"_projectDispatchAdmission":{"version":1,"owner":1,"tenant":null,
                "projectPath":project,"assignmentId":assignment,"revision":1,"recipientId":recipient}}}),
        "worker-outbox-pair",
    );
    let turn = pair["turn"]["turnId"].as_str().unwrap();
    let attempt = pair["attempt"]["attemptId"].as_str().unwrap();
    let bound = seed(
        "turn.attempt.bind",
        json!({"user_id":1,"attempt_id":attempt,"task_id":task}),
        "channel-worker-bind-attempt",
    );
    assert_eq!(bound["taskId"], task);
    let save_assignment = |revision, execution, receipt| {
        seed(
            "project.dispatch.commit",
            json!({"user_id":1,"project_path":project,"expected_revision":revision,"head":{},"changes":[
                {"collection":"assignments","id":assignment,"expected_version":revision,"value":{
                    "id":assignment,"request":{"projectPath":project,"recipientId":recipient,"coordinatorId":coordinator},
                    "grant":{"owner":1,"tenant":null,"revision":1},
                    "execution":execution,
                }},
            ]}),
            receipt,
        )
    };
    save_assignment(
        0,
        json!({"taskId":task,"turnId":turn,"attemptId":attempt}),
        "channel-worker-assignment",
    );
    seed(
        "integration.workspace.register",
        json!({"user_id":1,"project_root":project,"task_id":task,"title":"Owned channel worker",
            "workspace_path":checkout,"managed":true,"base_sha":"a".repeat(40),"now":1}),
        "channel-worker-checkout",
    );
    let mut approved = original;
    approved["source"] = json!({"path":file,"roots":[checkout],"worker":assignment});
    let mut missing = approved.clone();
    missing["source"]["worker"] = json!("another-worker");
    let mut wrong_root = approved.clone();
    wrong_root["source"]["roots"] = json!([project]);
    seed(
        "record.put",
        json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{WORKER_OUTBOX}"),
            "expected_version":0,"value":{"id":WORKER_OUTBOX,"attachments":[approved,missing,wrong_root],
                "origin":{"kind":"tool","conversationId":coordinator,"turnId":"coordinator-channel-send-turn"}}}),
        WORKER_OUTBOX,
    );
    let other_lead = "ob4514567890abcdef1234567890abcdee";
    seed(
        "record.put",
        json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{other_lead}"),
            "expected_version":0,"value":{"id":other_lead,"attachments":[approved],
                "origin":{"kind":"tool","conversationId":recipient,"turnId":"another-channel-send-turn"}}}),
        other_lead,
    );
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let route = |index| format!("/api/v4/channels/outbox/{WORKER_OUTBOX}/attachments/{index}");
    verify_image(server.address, &route(0));
    if global_router {
        eprintln!("Global Router original verified with an explicit assignment task ID");
        let historical = json!({"turnId":turn,"attemptId":attempt});
        save_assignment(1, historical.clone(), "channel-worker-attempt-only-record");
        verify_image(server.address, &route(0));
        save_assignment(
            2,
            json!({"turnId":"unrelated-turn","attemptId":attempt}),
            "channel-worker-wrong-turn",
        );
        let wrong = json_response(&get(server.address, &route(0)), 409);
        assert_eq!(wrong["code"], "attachment_worker_unknown");
        save_assignment(3, historical, "channel-worker-attempt-restored");
    }
    for wrong in [
        route(1),
        route(2),
        format!("/api/v4/channels/outbox/{other_lead}/attachments/0"),
    ] {
        let refused = json_response(&get(server.address, &wrong), 409);
        assert_eq!(refused["code"], "attachment_worker_unknown");
    }
    std::fs::write(&file, vec![0; IMAGE.len()]).unwrap();
    let changed = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(changed["code"], "attachment_changed");
    std::fs::write(file, IMAGE).unwrap();
    seed(
        "record.put",
        binding(&project, 1, 1, ""),
        "channel-worker-coordinator-unbound",
    );
    let unbound = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(unbound["code"], "attachment_worker_unknown");
    seed(
        "record.put",
        binding(&project, 1, 2, coordinator),
        "channel-worker-coordinator-rebound",
    );
    verify_image(server.address, &route(0));
    seed(
        "integration.workspace.discard",
        json!({"user_id":1,"project_root":project,"task_id":task,"now":2}),
        "channel-worker-checkout-discarded",
    );
    let discarded = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(discarded["code"], "attachment_worker_unknown");
}

#[cfg(unix)]
fn workspace_image(project: &Path) -> (PathBuf, Value) {
    let file = project.join("deliverables/report.jpg");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, IMAGE).unwrap();
    (
        file.clone(),
        json!({
            "name":"report.jpg","kind":"image","type":"image/jpeg","size":IMAGE.len(),
            "sha256":format!("{:x}", Sha256::digest(IMAGE)),"renditionOf":null,"state":"pending",
            "source":{"path":file,"roots":[project],"project":project},
        }),
    )
}

#[cfg(unix)]
fn verify_conversation(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str)) {
    let project = root.join("origin-project");
    let sibling = root.join("other-owned-project");
    let (file, mut original) = workspace_image(&project);
    let (_, mut other_root) = workspace_image(&sibling);
    for image in [&mut original, &mut other_root] {
        image["source"].as_object_mut().unwrap().remove("project");
    }
    let folders = root.join("data/config/folders.json");
    std::fs::create_dir_all(folders.parent().unwrap()).unwrap();
    std::fs::write(
        &folders,
        json!([{"id":"retained-attachment-roots","ownerUserId":1,
            "projectPaths":[project,sibling]}])
        .to_string(),
    )
    .unwrap();
    let conversation = "owned-channel-origin";
    let turn = "owned-channel-origin-turn";
    seed(
        "conversation.create",
        json!({"user_id":1,"conv_id":conversation,"settings":{"projectPath":project}}),
        "create-channel-origin-conversation",
    );
    seed(
        "turn.append_settled",
        json!({"user_id":1,"conversation_id":conversation,"command_id":turn,"turn_id":turn,
            "actor":"assistant","projection":{"content":"The original is attached."}}),
        turn,
    );
    let no_turn = "ob5614567890abcdef1234567890abcdee";
    for (item, turn) in [
        (CONVERSATION_OUTBOX, turn),
        (no_turn, "missing-origin-turn"),
    ] {
        seed(
            "record.put",
            json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{item}"),
                "expected_version":0,"value":{"id":item,"attachments":[original,other_root],
                    "origin":{"kind":"tool","conversationId":conversation,"turnId":turn}}}),
            item,
        );
    }
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let route = |item, index| format!("/api/v4/channels/outbox/{item}/attachments/{index}");
    let original_route = route(CONVERSATION_OUTBOX, 0);
    verify_image(server.address, &original_route);
    let other = json_response(&get(server.address, &route(CONVERSATION_OUTBOX, 1)), 409);
    assert_eq!(other["code"], "attachment_project_unknown");
    let missing = json_response(&get(server.address, &route(no_turn, 0)), 409);
    assert_eq!(missing["code"], "attachment_unavailable");
    std::fs::write(&file, vec![0; IMAGE.len()]).unwrap();
    let changed = json_response(&get(server.address, &original_route), 409);
    assert_eq!(changed["code"], "attachment_changed");
    std::fs::write(&file, IMAGE).unwrap();
    std::fs::write(folders, "[]").unwrap();
    let withdrawn = json_response(&get(server.address, &original_route), 409);
    assert_eq!(withdrawn["code"], "attachment_project_unknown");
}

#[cfg(unix)]
fn verify(root: PathBuf, connection: Value, seed: impl Fn(Value)) {
    let primary = root.join("projects/primary");
    let registered = root.join("projects/secondary");
    let foreign = root.join("projects/other-owner");
    let folder_config = root.join("data/config/folders.json");
    std::fs::create_dir_all(folder_config.parent().unwrap()).unwrap();
    let write_registration = |include_secondary: bool| {
        let mut paths = vec![&primary];
        if include_secondary {
            paths.push(&registered);
        }
        std::fs::write(
            &folder_config,
            json!([
                {"id":"personal-projects","ownerUserId":1,"projectPaths":paths},
                {"id":"foreign-projects","ownerUserId":2,"projectPaths":[foreign]},
            ])
            .to_string(),
        )
        .unwrap();
    };
    std::fs::create_dir_all(&primary).unwrap();
    write_registration(true);
    let (file, approved) = workspace_image(&registered);
    let (_, other_owner) = workspace_image(&foreign);
    let mut mismatched_snapshot = approved.clone();
    mismatched_snapshot["source"]["roots"] = json!([primary]);
    seed(
        json!({"namespace":"channels.v1","user_id":1,"key":format!("u1/outbox/{OUTBOX}"),
            "expected_version":0,
            "value":{"id":OUTBOX,"attachments":[approved,other_owner,mismatched_snapshot]},
        }),
    );
    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let route = |index| format!("/api/v4/channels/outbox/{OUTBOX}/attachments/{index}");
    verify_image(server.address, &route(0));

    let foreign = json_response(&get(server.address, &route(1)), 409);
    assert_eq!(foreign["code"], "attachment_project_unknown");
    let mismatched = json_response(&get(server.address, &route(2)), 409);
    assert_eq!(mismatched["code"], "attachment_unavailable");
    std::fs::write(&file, vec![0; IMAGE.len()]).unwrap();
    let changed = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(changed["code"], "attachment_changed");

    std::fs::write(&file, IMAGE).unwrap();
    write_registration(false);
    let revoked = json_response(&get(server.address, &route(0)), 409);
    assert_eq!(revoked["code"], "attachment_project_unknown");
}

#[cfg(unix)]
fn verify_image(address: SocketAddr, route: &str) {
    let response = request_with_body_bytes(address, "GET", route, None, "");
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split])
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        headers.starts_with("http/1.1 200 "),
        "{}",
        String::from_utf8_lossy(&response)
    );
    assert!(headers.contains("content-type: image/jpeg"));
    assert!(headers.contains("cache-control: private, no-store"));
    assert_eq!(&response[split + 4..], IMAGE);
    let head = request(address, "HEAD", route);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert!(head
        .to_ascii_lowercase()
        .contains(&format!("content-length: {}", IMAGE.len())));
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
}
