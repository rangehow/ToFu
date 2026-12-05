//! Public shared-file list projection through real storage authorities and a synthetic file tree.

use super::knowledge_batch_upload::json_response;
use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;

const LIST: &str = "/api/v4/project/coordination/shared-files";

#[test]
fn sqlite_project_shared_files_are_observed_and_paginated() {
    let root = scratch("sqlite-project-shared-files");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| sql.seed(op, payload, id),
    );
}

#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_project_shared_files_are_observed_and_paginated() {
    let root = scratch("tofudb-project-shared-files");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,
        "ownerId":1,"tenantId":1,
    });
    let file = root.join("fixture-authority.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    let storage = tofu_front_host::storage_auth::open_storage_client(&file, 1).unwrap();
    verify(root, connection, |op, payload, id| {
        storage
            .command(op, payload.as_object(), Some(id), None)
            .unwrap_or_else(|err| panic!("{op} fixture seed failed: {err:?}"))
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let project_identity = project.metadata().unwrap();
    let project = project.to_str().unwrap();
    let conversation = "owned-share-source";
    let turn = "share-notes-message";
    seed(
        "conversation.create",
        json!({
            "user_id":1, "conv_id":conversation, "title":"Share notes",
            "settings":{"projectPath":project},
        }),
        "shared-file-create-conversation",
    );
    let receipt = seed(
        "turn.append_settled",
        json!({
            "user_id":1, "conversation_id":conversation, "command_id":turn,
            "turn_id":turn, "actor":"human", "projection":{"content":"Share the notes"},
        }),
        turn,
    );
    let revision = &receipt["turn"]["projectionRevision"];
    assert_eq!(revision, 1, "{receipt}");

    let content = b"an original project note";
    let digest = format!("{:x}", Sha256::digest(content));
    let mut entries: Vec<_> = (0..17)
        .map(|index| {
            let path = format!("note-{index}.txt");
            std::fs::write(Path::new(project).join(&path), content).unwrap();
            json!({
                "root":project, "rootIdentity":[project_identity.dev(),project_identity.ino()],
                "commandId":format!("share-{index}"), "requestDigest":"0".repeat(64), "tenant":null,
                "entry":{
                    "id":format!("note-{index}"), "revision":1, "path":path,
                    "purpose":"Review project notes", "digest":digest, "byteLength":content.len(),
                    "source":{
                        "kind":"human","subject":"1",
                        "authorizationSource":{
                            "conversationId":conversation,"turnId":turn,"projectionRevision":revision,
                        },
                        "assignmentId":null,"grantRevision":null,"taskId":null,
                    },
                    "checkpointSha":null,"knowledgeState":"adopted","status":"current",
                    "observedDigest":null,"replacementPath":null,"updatedAt":1,
                },
            })
        })
        .collect();
    let worker_workspace = root.join("candidate-workspace");
    std::fs::create_dir(&worker_workspace).unwrap();
    std::fs::write(worker_workspace.join("note-16.txt"), content).unwrap();
    let worker_identity = worker_workspace.metadata().unwrap();
    let worker_task = "owned-files-task";
    let worker_assignment = "owned-files-assignment";
    seed(
        "project.dispatch.commit",
        json!({
            "user_id":1,"project_path":project,"expected_revision":0,"head":{},
            "changes":[{"collection":"assignments","id":worker_assignment,"expected_version":0,"value":{
                "id":worker_assignment,"request":{"projectPath":project,"recipientId":conversation},
                "grant":{"owner":1,"tenant":null,"revision":1},
            }}],
        }),
        "owned-files-assignment-row",
    );
    seed(
        "integration.workspace.register",
        json!({
            "user_id":1,"project_root":project,"task_id":worker_task,"title":"Owned candidate",
            "workspace_path":worker_workspace,"managed":false,"base_sha":"a".repeat(40),"now":1,
        }),
        "owned-files-workspace-row",
    );
    entries[0]["entry"]["source"]["assignmentId"] = json!(worker_assignment);
    entries[0]["entry"]["source"]["grantRevision"] = json!(1);
    entries[0]["entry"]["source"]["taskId"] = json!(worker_task);
    entries[0]["entry"]["checkpointSha"] = json!("a".repeat(40));
    entries[16]["root"] = json!(worker_workspace);
    entries[16]["rootIdentity"] = json!([worker_identity.dev(), worker_identity.ino()]);
    entries[16]["entry"]["knowledgeState"] = json!("candidate");
    entries[16]["entry"]["source"] = json!({
        "kind":"files_grant","subject":"owned-worker", "authorizationSource":null,
        "assignmentId":worker_assignment,"grantRevision":1,"taskId":worker_task,
    });
    entries[5]["rootIdentity"] = json!([project_identity.dev(), project_identity.ino() + 1]);
    let mut row = json!({
        "namespace":"project.shared-files.v1",
        "key":format!("1:{:x}", Sha256::digest(project)),
        "user_id":1,"expected_version":0,
        "value":{"owner":1,"projectPath":project,"tenant":null,"entries":entries},
    });
    assert_eq!(
        seed("record.put", row.clone(), "initial-shared-file-page")["version"],
        1
    );

    std::fs::write(Path::new(project).join("note-1.txt"), b"updated note").unwrap();
    std::fs::remove_file(Path::new(project).join("note-2.txt")).unwrap();
    std::fs::write(Path::new(project).join("note-3.txt"), [0xff]).unwrap();
    std::fs::write(Path::new(project).join("note-4.txt"), vec![b'x'; 262_145]).unwrap();
    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    let url = format!("{LIST}?path={}", project.replace('/', "%2F"));
    let first_response = request(server.address, "GET", &url);
    let first = json_response(&first_response, 200);
    let page = &first["data"];
    assert_eq!(page["projectPath"], project);
    assert_eq!(page["revision"], 1);
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 16);
    assert_eq!(entries[0]["status"], "current");
    assert_eq!(entries[0]["observedDigest"], digest);
    assert_eq!(entries[1]["status"], "changed");
    assert_eq!(entries[1]["digest"], digest);
    assert_eq!(
        entries[1]["observedDigest"],
        format!("{:x}", Sha256::digest(b"updated note"))
    );
    assert_eq!(entries[2]["status"], "missing");
    assert!(entries[2]["observedDigest"].is_null());
    assert_eq!(entries[3]["status"], "unsafe");
    assert!(entries[3]["observedDigest"].is_null());
    assert_eq!(entries[4]["status"], "oversized");
    assert!(entries[4]["observedDigest"].is_null());
    assert_eq!(entries[5]["status"], "unsafe");
    assert!(entries[5]["observedDigest"].is_null());
    assert!(entries.iter().all(|entry| {
        entry.get("root").is_none()
            && entry.get("rootIdentity").is_none()
            && entry.get("requestDigest").is_none()
            && entry.get("commandId").is_none()
            && entry.get("tenant").is_none()
            && entry.get("entry").is_none()
            && entry.get("content").is_none()
    }));
    let cursor = page["nextCursor"].as_str().unwrap();
    let next = format!("{url}&cursor={cursor}");
    let second = json_response(&request(server.address, "GET", &next), 200);
    assert_eq!(second["data"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(second["data"]["entries"][0]["id"], "note-16");
    assert_eq!(second["data"]["entries"][0]["status"], "current");
    assert_eq!(
        second["data"]["entries"][0]["source"]["kind"],
        "files_grant"
    );
    assert!(second["data"]["nextCursor"].is_null());

    let head = request(server.address, "HEAD", &url);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(head.split_once("\r\n\r\n").unwrap().1, "");
    assert_eq!(etag(&head), etag(&first_response));

    json_response(
        &request(server.address, "GET", &format!("{url}&cursor=malformed")),
        400,
    );
    row["expected_version"] = json!(1);
    assert_eq!(
        seed("record.put", row.clone(), "bump-shared-file-page")["version"],
        2
    );
    json_response(&request(server.address, "GET", &next), 400);
    let updated = json_response(&request(server.address, "GET", &url), 200);
    assert_eq!(updated["data"]["revision"], 2);

    row["expected_version"] = json!(2);
    row["value"]["owner"] = json!(2);
    seed("record.put", row.clone(), "foreign-shared-file-owner");
    json_response(&request(server.address, "GET", &url), 403);

    row["expected_version"] = json!(3);
    row["value"]["owner"] = json!(1);
    row["value"]["tenant"] = json!("different-tenant");
    seed("record.put", row, "foreign-shared-file-record");
    json_response(&request(server.address, "GET", &url), 403);
}

fn etag(response: &str) -> &str {
    response
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(field, value)| field.eq_ignore_ascii_case("etag").then(|| value.trim()))
        .expect("shared file page ETag")
}
