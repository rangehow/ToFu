//! A knowledge delete removes library membership without invalidating committed Turns.
use super::knowledge_batch_upload::{json_response, multipart, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const LIBRARY: &str = "/api/v4/knowledge/documents";
const COMPOSER: &str = "/api/v4/media/attachments";

#[test]
fn removes_only_library_membership_through_sqlite() {
    let root = scratch("knowledge-library-delete-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|op, body, cmd| sidecar.seed(op, body, cmd));
    let sqlite = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut other = sqlite.clone();
    other["ownerId"] = json!(2);
    verify_removal(root, sqlite, other);
}

#[test]
fn removes_only_library_membership_through_tofu_db() {
    let root = scratch("knowledge-library-delete-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other_authority = authority_with_owner(Some(database), 2);
    let other = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        other_authority.port,
        TOKEN.as_bytes(),
        2,
        Some(1),
    ))
    .unwrap();
    other.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_other(|op, body, cmd| {
        other
            .command(op, body.as_object(), Some(cmd), None)
            .unwrap()
    });
    verify_removal(
        root,
        json!({
            "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
        json!({
            "host":"127.0.0.1","port":other_authority.port,"token":TOKEN,"ownerId":2,"tenantId":1,
        }),
    );
}

fn verify_removal(root: PathBuf, connection: Value, foreign_connection: Value) {
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let other = start_server_at_connection(
        scratch(&format!("{}-foreign-delete", server.address.port())),
        foreign_connection.clone(),
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let file = root.join("owner-storage.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    let storage = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let library = |name: &str, body: &[u8]| -> Value {
        json_response(&multipart(&server, LIBRARY, &[("files", name, body)]), 200)["data"]
            ["indexed"][0]
            .clone()
    };
    let composer = |name: &str, body: &[u8]| -> Value {
        json_response(&multipart(&server, COMPOSER, &[("file", name, body)]), 200)["data"]
            ["attachment"]
            .clone()
    };
    let delete = |id: &str, status| {
        json_response(
            &request(server.address, "DELETE", &format!("{LIBRARY}/{id}")),
            status,
        )
    };
    let get_source = |url: &str| get(server.address, url);
    let sources = server.data_dir.join("knowledge-files/1/sources");
    let index_source = |id: &str| sources.join(format!("{id}.source"));

    let alone = library("library.txt", b"Library-only source to remove.");
    let alone_id = alone["id"].as_str().unwrap();
    let foreign_file = root.join("foreign-storage.json");
    std::fs::write(&foreign_file, foreign_connection.to_string()).unwrap();
    let foreign_storage =
        StorageV2Client::new(read_connection_file(&foreign_file).unwrap()).unwrap();
    foreign_storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let decoy = "foreign-document-decoy";
    foreign_storage
        .command(
            "turn.append_settled",
            json!({
                "conversation_id":decoy,"user_id":2,"command_id":decoy,
                "actor":"human","turn_id":decoy,
                "projection":{"content":"Foreign-only reference","attachments":[{
                    "kind":"document","attachmentId":alone_id
                }]},
                "conversation_defaults":{"allowCreate":true}
            })
            .as_object(),
            Some(decoy),
            None,
        )
        .unwrap();
    let foreign = request_with_token(
        other.address,
        "DELETE",
        &format!("{LIBRARY}/{alone_id}"),
        Some(OTHER_KEY),
    );
    json_response(&foreign, 404);
    assert!(index_source(alone_id).is_file());
    let response = delete(alone_id, 200);
    assert!(response["data"]["documents"]
        .as_array()
        .unwrap()
        .iter()
        .all(|doc| doc["id"] != alone_id));
    assert!(!index_source(alone_id).exists());
    assert!(get_source(alone["sourceUrl"].as_str().unwrap()).starts_with("HTTP/1.1 404 "));
    assert!(
        get(server.address, &format!("{LIBRARY}/{alone_id}/content")).starts_with("HTTP/1.1 404 ")
    );
    delete(alone_id, 404);
    delete("missing-document", 404);

    let draft = composer(
        "unsent.txt",
        b"Unsubmitted draft has no library membership.",
    );
    let draft_id = draft["attachmentId"].as_str().unwrap();
    delete(draft_id, 404);
    assert!(index_source(draft_id).is_file());

    for (number, library_first, old_scope) in [(0, false, false), (1, true, false), (2, true, true)]
    {
        let conv = format!("knowledge-shared-{number}");
        let text = format!("Preserve the original committed for Turn {number}.");
        let source = if library_first {
            library("keep.txt", text.as_bytes())
        } else {
            composer("keep.txt", text.as_bytes())
        };
        let id = source[if library_first { "id" } else { "attachmentId" }]
            .as_str()
            .unwrap();
        let submit = request_with_body(server.address, "POST", &format!("/api/v4/conversations/{conv}/turns"), None,
            &json!({
                "commandId":conv,"message":{"text":"","attachments":[{"kind":"document","attachmentId":id}]},
                "conversation":{"allowCreate":true},"config":{"model":"gpt-4.1"},
            }).to_string());
        let turn = json_response(&submit, 200)["data"]["submittedTurn"]["turnId"].clone();
        if !library_first {
            let shared = library("keep.txt", text.as_bytes());
            assert_eq!(shared["id"], id);
            assert_eq!(shared["scope"], "shared");
        }
        if old_scope {
            // Recreate the old durable bug using the actual submitted Turn above.
            let document = storage
                .query(
                    "knowledge.document.metadata",
                    json!({"user_id":1,"document_id":id}).as_object(),
                    None,
                    None,
                )
                .unwrap();
            let result = storage
                .command(
                    "knowledge.document.patch",
                    json!({
                        "user_id":1,"document_id":id,"expected_scope":"shared",
                        "expected_sha256":document["sha256"],"updates":{"scope":"library"},
                    })
                    .as_object(),
                    Some("legacy-library-scope"),
                    None,
                )
                .unwrap();
            assert_eq!(result["scope"], "library");
        } else {
            // A stale library-only deletion cannot win after the attachment commits.
            let stale = storage
                .command(
                    "knowledge.document.delete",
                    json!({"user_id":1,"document_id":id,"expected_scope":"library"}).as_object(),
                    Some(&format!("stale-library-delete-{number}")),
                    None,
                )
                .unwrap();
            assert_eq!(stale["scope_mismatch"], true);
        }
        let foreign = request_with_token(
            other.address,
            "DELETE",
            &format!("{LIBRARY}/{id}"),
            Some(OTHER_KEY),
        );
        json_response(&foreign, 404);
        let unshared = delete(id, 200);
        assert!(unshared["data"]["documents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|doc| doc["id"] != id));
        delete(id, 404);
        let metadata = storage
            .query(
                "knowledge.document.metadata",
                json!({"user_id":1,"document_id":id}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(metadata["scope"], "attachment");
        let stored_turn = storage
            .query(
                "turn.get",
                json!({"user_id":1,"conversation_id":conv,"turn_id":turn}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            stored_turn["projection"]["attachments"][0]["attachmentId"],
            id
        );
        assert_eq!(std::fs::read(&index_source(id)).unwrap(), text.as_bytes());
        let downloaded = get_source(source["sourceUrl"].as_str().unwrap());
        assert_eq!(downloaded.split_once("\r\n\r\n").unwrap().1, text);
    }
}

#[test]
fn media_delete_fences_scope_changes_through_sqlite() {
    let root = scratch("media-delete-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    verify_media_delete_scopes(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        &sidecar.authority,
    );
}

#[test]
fn media_delete_fences_scope_changes_through_tofu_db() {
    let root = scratch("media-delete-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    verify_media_delete_scopes(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        &authority,
    );
}

fn verify_media_delete_scopes(root: PathBuf, connection: Value, authority: &FakeAuthority) {
    let server = start_server_at_connection(root, connection, |_, _| {});
    let composer = |text: &str| {
        json_response(
            &multipart(&server, COMPOSER, &[("file", "note.txt", text.as_bytes())]),
            200,
        )["data"]["attachment"]
            .clone()
    };
    let publish = |text: &str| {
        json_response(
            &multipart(&server, LIBRARY, &[("files", "note.txt", text.as_bytes())]),
            200,
        )["data"]["indexed"][0]
            .clone()
    };
    let share = |conv: &str, text: &str| {
        let doc = composer(text);
        let id = doc["attachmentId"].as_str().unwrap();
        let submit = request_with_body(
            server.address, "POST", &format!("/api/v4/conversations/{conv}/turns"), None,
            &json!({
                "commandId":conv,"message":{"text":"","attachments":[{"kind":"document","attachmentId":id}]},
                "conversation":{"allowCreate":true},"config":{"model":"gpt-4.1"},
            }).to_string());
        json_response(&submit, 200);
        assert_eq!(publish(text)["scope"], "shared");
        doc
    };
    let block_delete = |path: &str, operation: &'static str, concurrent: &dyn Fn()| {
        let (arrived, reached) = mpsc::channel();
        let (release, released) = mpsc::channel();
        *authority.pause.lock().unwrap() = Some(PausedStorageCommand {
            operation,
            kind: None,
            disconnect: false,
            arrived,
            release: released,
        });
        thread::scope(|scope| {
            let address = server.address;
            let pending = scope.spawn(move || request(address, "DELETE", path));
            assert!(reached
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_some());
            concurrent();
            release.send(()).unwrap();
            pending.join().unwrap()
        })
    };

    let text = "Publishing during explicit draft removal keeps the library source.";
    let draft = composer(text);
    let id = draft["attachmentId"].as_str().unwrap();
    let stale_draft = block_delete(
        &format!("{COMPOSER}/{id}"),
        "knowledge.document.delete",
        &|| {
            let library = publish(text);
            assert_eq!(library["id"], id);
            assert_eq!(library["scope"], "library");
        },
    );

    let shared = share(
        "shared-before-media-delete",
        "The shared file loses library membership first.",
    );
    let shared_id = shared["attachmentId"].as_str().unwrap();
    let stale_shared = block_delete(
        &format!("{COMPOSER}/{shared_id}"),
        "knowledge.document.patch",
        &|| {
            json_response(
                &request(server.address, "DELETE", &format!("{LIBRARY}/{shared_id}")),
                200,
            );
        },
    );

    let text = "Publishing during composer cancellation keeps the library source.";
    let draft = composer(text);
    let cancel_id = draft["attachmentId"].as_str().unwrap();
    let stale_cancel = block_delete(
        &format!("{COMPOSER}/{cancel_id}?draft=1"),
        "knowledge.document.delete",
        &|| {
            assert_eq!(publish(text)["id"], cancel_id);
        },
    );
    assert!(
        [&stale_draft, &stale_shared, &stale_cancel].into_iter().all(|r| r.starts_with("HTTP/1.1 409 ")),
        "stale explicit draft: {stale_draft}\nstale shared: {stale_shared}\nstale cancel: {stale_cancel}"
    );
    for library_id in [id, cancel_id] {
        json_response(
            &get(server.address, &format!("{LIBRARY}/{library_id}/content")),
            200,
        );
        json_response(
            &request(
                server.address,
                "DELETE",
                &format!("{COMPOSER}/{library_id}"),
            ),
            404,
        );
    }
    json_response(
        &get(server.address, &format!("{COMPOSER}/{shared_id}")),
        200,
    );
    assert_eq!(
        json_response(
            &get(server.address, &format!("{LIBRARY}/{shared_id}/content")),
            200
        )["data"]["document"]["scope"],
        "attachment"
    );
    json_response(
        &request(server.address, "DELETE", &format!("{COMPOSER}/{shared_id}")),
        200,
    );
    json_response(
        &get(server.address, &format!("{COMPOSER}/{shared_id}")),
        404,
    );

    let doc = share(
        "shared-explicit-media-delete",
        "Explicit removal of shared attachment preserves library content.",
    );
    let shared_id = doc["attachmentId"].as_str().unwrap();
    json_response(
        &request(
            server.address,
            "DELETE",
            &format!("{COMPOSER}/{shared_id}?draft=1"),
        ),
        409,
    );
    json_response(
        &request(server.address, "DELETE", &format!("{COMPOSER}/{shared_id}")),
        200,
    );
    json_response(
        &get(server.address, &format!("{LIBRARY}/{shared_id}/content")),
        200,
    );
    json_response(
        &request(server.address, "DELETE", &format!("{COMPOSER}/{shared_id}")),
        404,
    );
}
