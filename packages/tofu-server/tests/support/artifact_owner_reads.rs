//! The public artifact library pages only over rows with durable owner evidence.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const ARTIFACTS: &str = "/api/v4/artifacts";

#[test]
fn artifact_reads_filter_before_limiting_through_sqlite() {
    verify_artifacts_through_sqlite(None);
}

#[test]
#[ignore = "certifies installed, network-isolated Chromium via the actual artifact HTTP route"]
fn artifact_pdf_renders_through_sqlite() {
    let browser = tofu_browser::pdf_print::managed_chromium(Path::new("."))
        .expect("install managed Chromium before running PDF certification");
    verify_artifacts_through_sqlite(Some(&browser));
}

fn verify_artifacts_through_sqlite(browser: Option<&Path>) {
    let root = scratch("artifact-owner-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|op, body, id| sidecar.seed(op, body, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    let owner_storage = fixture_storage(&root, 1, &owner);
    let foreign_storage = fixture_storage(&root, 2, &foreign);
    let turns = seed_conversations(&owner_storage, &foreign_storage);
    for (index, (mut body, id)) in seed_artifacts(&turns).into_iter().enumerate() {
        body["user_id"] = json!(index + 1);
        let result = sidecar.seed("artifact.create", body, &id);
        assert_eq!(result["artifact"]["id"], id);
    }
    let unproven = sidecar.seed(
        "artifact.create",
        json!({
            "user_id":1,"artifact_id":"unproven-artifact","conv_id":"owner-conversation",
            "source":"inline_fence","format":"markdown","title":"Unproven",
            "content":"# Missing durable origin","created_at":3000,
        }),
        "seed-unproven-artifact",
    );
    assert_eq!(unproven["artifact"]["id"], "unproven-artifact");
    // Recreate metadata from before the authority persisted the artifact owner.
    sidecar.execute_fixture_sql(
        "UPDATE chat_artifacts SET meta='{}' WHERE id IN ('owner-artifact','foreign-artifact','unproven-artifact')",
    );
    persist_response_text_fixture(&owner_storage);
    persist_response_attachment_fixture(&owner_storage);
    persist_active_response_fixtures(&owner_storage);
    verify_reads(root, owner, foreign, browser, &owner_storage);
    verify_response_snapshot(&owner_storage, &foreign_storage);
    // The historical producer supplied a task ID but left msg_id empty. Its
    // business metadata alone cannot replace the SQLite authority's ownership marker.
    sidecar.execute_fixture_sql(
        "UPDATE chat_artifacts SET meta=json_remove(meta, '$._tofu_sql_artifact_owner_v1') \
         WHERE id='legacy-response-image'",
    );
    assert_eq!(response_snapshot(&owner_storage), Value::Null);
    assert_eq!(response_snapshot(&foreign_storage), Value::Null);
    let unproven = owner_storage
        .query(
            "artifact.get",
            json!({
                "artifact_id":"unproven-artifact","include_content":true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(unproven, Value::Null);
}

#[test]
fn artifact_reads_filter_before_limiting_through_tofu_db() {
    verify_artifacts_through_tofu_db(None);
}

#[test]
#[ignore = "certifies installed, network-isolated Chromium via the actual artifact HTTP route"]
fn artifact_pdf_renders_through_tofu_db() {
    let browser = tofu_browser::pdf_print::managed_chromium(Path::new("."))
        .expect("install managed Chromium before running PDF certification");
    verify_artifacts_through_tofu_db(Some(&browser));
}

fn verify_artifacts_through_tofu_db(browser: Option<&Path>) {
    let root = scratch("artifact-owner-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other = authority_with_owner(Some(database), 2);
    let owner =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let foreign =
        json!({"host":"127.0.0.1","port":other.port,"token":TOKEN,"ownerId":2,"tenantId":1});
    let owner_storage = fixture_storage(&root, 1, &owner);
    let foreign_storage = fixture_storage(&root, 2, &foreign);
    seed_other(|op, body, id| {
        foreign_storage
            .command(op, body.as_object(), Some(id), None)
            .unwrap()
    });
    let turns = seed_conversations(&owner_storage, &foreign_storage);
    for ((body, id), storage) in seed_artifacts(&turns)
        .into_iter()
        .zip([&owner_storage, &foreign_storage])
    {
        let result = storage
            .command("artifact.create", body.as_object(), Some(&id), None)
            .unwrap();
        assert_eq!(result["artifact"]["id"], id);
    }
    persist_response_text_fixture(&owner_storage);
    persist_response_attachment_fixture(&owner_storage);
    persist_active_response_fixtures(&owner_storage);
    verify_reads(root, owner, foreign, browser, &owner_storage);
    verify_response_snapshot(&owner_storage, &foreign_storage);
}

fn response_snapshot(storage: &StorageV2Client) -> Value {
    storage
        .query(
            "artifact.get",
            json!({
                "artifact_id":"legacy-response-image","include_content":true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap()
}

fn verify_response_snapshot(owner: &StorageV2Client, foreign: &StorageV2Client) {
    // The deployed producer stores the encoded image as an immutable artifact
    // blob. This is the same valid 1x1 PNG used by the front host image tests.
    let content = json!({
        "version":1,
        "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR412P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC",
    }).to_string();
    let meta = json!({
        "responseAsset": {
            "version":1,"ownerUserId":1,"alt":"Historical response image",
            "mime":"image/png","width":1,"height":1,"sizeBytes":69,
            "sha256":"4baa48551652c78c81ac1ef6da7850670b04d5bf506d8ac2cba0fbffedebeb59",
        },
    });
    let request = json!({
        "user_id":1,"artifact_id":"legacy-response-image","conv_id":"owner-unrelated-conversation",
        "task_id":"legacy-response-image-task","source":"response_asset","format":"markdown",
        "title":"Response image","content":content,"meta":meta,"created_at":2500,
    });
    let receipt = owner
        .command(
            "artifact.create",
            request.as_object(),
            Some("native-response-image-storage-fixture"),
            None,
        )
        .unwrap();
    assert_eq!(receipt["artifact"]["id"], "legacy-response-image");
    let stored = response_snapshot(owner);
    assert_eq!(stored["source"], "response_asset");
    assert_eq!(stored["conv_id"], "owner-unrelated-conversation");
    assert_eq!(stored["msg_id"], "");
    assert_eq!(stored["content"], content);
    assert_eq!(stored["meta"], meta);
    assert_eq!(response_snapshot(foreign), Value::Null);
}

const RESPONSE_TEXT: &str = "发布产物原文\nplain text from the persisted snapshot\n";

const RESPONSE_ATTACHMENT: &[u8] = include_bytes!("../fixtures/composer-document.docx");
const ACTIVE_RESPONSE_FILES: [(&str, &str, &str, &str); 2] = [
    ("html", "snapshot.html", "text/html", "<!doctype html><script>void 0</script><p>HTML snapshot</p>\n"),
    ("svg", "snapshot.svg", "image/svg+xml", "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>void 0</script><text>SVG snapshot</text></svg>\n"),
];

fn persist_active_response_fixtures(storage: &StorageV2Client) {
    for (expected, filename, mime, content) in ACTIVE_RESPONSE_FILES {
        let (format, mut info) =
            tofu_core_utils::artifacts::response_file_info(content.as_bytes(), filename).unwrap();
        assert_eq!(format, expected);
        assert_eq!(info["mime"], mime);
        assert_eq!(info["scriptRisk"], true);
        info.insert("ownerUserId".into(), json!(1));
        let id = format!("published-{format}-snapshot");
        let request = json!({
            "user_id":1, "artifact_id":id, "conv_id":"owner-unrelated-conversation",
            "task_id":"file-publication", "source":"response_file", "format":format,
            "title":"Published snapshot", "content":content, "created_at":27,
            "meta":{"responseFile":info},
        });
        let response = storage
            .command("artifact.create", request.as_object(), Some(&id), None)
            .unwrap();
        assert_eq!(response["artifact"]["id"], id);
        assert_eq!(response["artifact"]["format"], format);
    }
}

fn verify_active_response_downloads(owner: SocketAddr, foreign: SocketAddr) {
    let mut unavailable = Vec::new();
    for (format, filename, mime, expected) in ACTIVE_RESPONSE_FILES {
        let artifact = format!("/api/artifacts/published-{format}-snapshot");
        let alias = format!("/api/response-assets/artifacts/published-{format}-snapshot?conversationId=owner-unrelated-conversation");
        for (path, query_separator) in [
            (format!("{artifact}/download"), "?"),
            (format!("{alias}&download=1"), "&"),
        ] {
            for interactive in [false, true] {
                let path = if interactive {
                    format!("{path}{query_separator}interactive=1")
                } else {
                    path.clone()
                };
                let response = get(owner, &path);
                let (headers, body) = response.split_once("\r\n\r\n").unwrap();
                if !headers.starts_with("HTTP/1.1 200 ") {
                    unavailable.push(format!("{path}: {}", headers.lines().next().unwrap()));
                    continue;
                }
                assert_eq!(body, expected);
                let expected_mime = if interactive { mime } else { "text/plain" };
                assert!(headers.contains(&format!("content-type: {expected_mime}\r\n")));
                let download_name = if interactive {
                    filename.to_owned()
                } else {
                    format!("{filename}.txt")
                };
                assert!(headers.contains(&format!(
                    "content-disposition: attachment; filename=\"{download_name}\""
                )));
                assert!(headers.contains("x-content-type-options: nosniff"));
                assert!(headers.contains("cache-control: private, no-store"));
                assert!(headers.contains("content-security-policy: default-src 'none'; sandbox"));
                assert_eq!(headers.contains("warning: 299 tofu "), interactive);
                let head = request_with_token(owner, "HEAD", &path, None);
                let (headers, body) = head.split_once("\r\n\r\n").unwrap();
                assert!(headers.starts_with("HTTP/1.1 200 "), "{path}: {headers}");
                assert!(headers.contains(&format!("content-length: {}", expected.len())));
                assert!(body.is_empty());
                json_response(
                    &request_with_token(foreign, "GET", &path, Some(OTHER_KEY)),
                    404,
                );
            }
        }
        for path in [
            format!("{artifact}/raw?interactive=1"),
            format!("{artifact}/view?interactive=1"),
            format!("{artifact}/export?format=pdf"),
            alias.replace("owner-unrelated-conversation", "owner-conversation")
                + "&download=1&interactive=1",
        ] {
            json_response(&get(owner, &path), 404);
        }
    }
    assert!(unavailable.is_empty(), "{}", unavailable.join("\n"));
}

fn persist_response_attachment_fixture(storage: &StorageV2Client) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let (format, mut info) =
        tofu_core_utils::artifacts::response_file_info(RESPONSE_ATTACHMENT, "retained.docx")
            .unwrap();
    assert_eq!(format, "file");
    info.insert("ownerUserId".into(), json!(1));
    let envelope = tofu_core_utils::artifacts::dispatch(
        &mut tofu_core_utils::rpc::RpcState,
        "art_response_file_envelope",
        &json!({"data_b64":STANDARD.encode(RESPONSE_ATTACHMENT)}),
    )
    .unwrap();
    let mut corrupted = info.clone();
    corrupted.insert("sha256".into(), json!("0".repeat(64)));
    for (id, origin, receipt) in [
        ("issued-binary-file", "owner-unrelated-conversation", info),
        ("corrupt-binary-file", "owner-conversation", corrupted),
    ] {
        let request = json!({
            "user_id":1, "artifact_id":id, "conv_id":origin,
            "task_id":"file-publication", "source":"response_file",
            "format":"markdown", "title":"Published attachment", "content":envelope,
            "created_at":26, "meta":{"responseFile":receipt},
        });
        let response = storage
            .command("artifact.create", request.as_object(), Some(id), None)
            .unwrap();
        assert_eq!(response["artifact"]["id"], id);
        assert_eq!(response["artifact"]["format"], "markdown");
    }
}

fn persist_response_text_fixture(storage: &StorageV2Client) {
    use sha2::{Digest, Sha256};
    for (id, origin, filename, mime, data, receipt_owner) in [
        (
            "issued-text-file",
            "owner-unrelated-conversation",
            "retained.txt",
            "text/plain",
            RESPONSE_TEXT,
            1,
        ),
        (
            "issued-markdown-file",
            "owner-unrelated-conversation",
            "retained.md",
            "text/markdown",
            "# Retained Markdown\n",
            1,
        ),
        (
            "corrupt-text-file",
            "owner-conversation",
            "retained.txt",
            "text/plain",
            RESPONSE_TEXT,
            1,
        ),
        (
            "foreign-receipt-text",
            "owner-unrelated-conversation",
            "retained.txt",
            "text/plain",
            "different immutable bytes",
            2,
        ),
    ] {
        let sha256 = if id == "corrupt-text-file" {
            "c".repeat(64)
        } else {
            format!("{:x}", Sha256::digest(data.as_bytes()))
        };
        let request = json!({
            "user_id":1,"artifact_id":id,"conv_id":origin,"task_id":"file-publication",
            "source":"response_file","format":"markdown","title":"Published response file",
            "content":data,"created_at":25,
            "meta":{"responseFile":{
                "version":1,"kind":"document","filename":filename,"mime":mime,
                "sizeBytes":data.len(),"sha256":sha256,"scriptRisk":false,"ownerUserId":receipt_owner,
            }},
        });
        let response = storage
            .command("artifact.create", request.as_object(), Some(id), None)
            .unwrap();
        assert_eq!(response["artifact"]["id"], id);
    }
}

fn fixture_storage(root: &Path, owner: u64, connection: &Value) -> StorageV2Client {
    let file = root.join(format!("artifact-storage-{owner}.json"));
    std::fs::write(&file, connection.to_string()).unwrap();
    let storage = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    storage
}

fn seed_turn(
    storage: &StorageV2Client,
    owner: u64,
    conversation: &str,
    turn: &str,
    content: &str,
) -> String {
    let result = storage
        .command(
            "turn.append_settled",
            json!({
                "user_id":owner,"conversation_id":conversation,"command_id":turn,"turn_id":turn,
                "actor":"assistant","projection":{"content":content},
                "conversation_defaults":{"allowCreate":true},
            })
            .as_object(),
            Some(turn),
            None,
        )
        .unwrap();
    assert_eq!(result["turn"]["turnId"], turn);
    turn.to_owned()
}

fn seed_conversations(owner: &StorageV2Client, foreign: &StorageV2Client) -> [String; 2] {
    seed_turn(
        owner,
        1,
        "owner-unrelated-conversation",
        "unrelated-owner-turn",
        "Unrelated history",
    );
    seed_turn(
        foreign,
        2,
        "foreign-unrelated-conversation",
        "unrelated-foreign-turn",
        "Unrelated history",
    );
    [
        seed_turn(
            owner,
            1,
            "owner-conversation",
            "owner-source",
            "Durable artifact source",
        ),
        seed_turn(
            foreign,
            2,
            "foreign-conversation",
            "foreign-source",
            "Durable artifact source",
        ),
    ]
}

fn seed_artifacts(turns: &[String; 2]) -> [(Value, String); 2] {
    let artifact = |id: &str, conversation: &str, turn: &str, created_at: u64| {
        (
            json!({
                "artifact_id":id,"conv_id":conversation,"msg_id":turn,
                "source":"inline_fence","format":fixture_format(id),"title":id,
                "content":raw_fixture(id),"created_at":created_at,
            }),
            id.to_owned(),
        )
    };
    [
        artifact("owner-artifact", "owner-conversation", &turns[0], 1000),
        artifact("foreign-artifact", "foreign-conversation", &turns[1], 2000),
    ]
}

fn fixture_format(id: &str) -> &'static str {
    if id == "foreign-artifact" {
        "html"
    } else {
        "markdown"
    }
}

fn raw_fixture(id: &str) -> String {
    if fixture_format(id) == "html" {
        return "<h1>产物 HTML preview</h1><script>/* ignored preview script */</script>".into();
    }
    format!("# {id}\n\n产物原文 <b>retained source</b>\n")
}

fn verify_working_fact_citation(address: SocketAddr) {
    use sha2::{Digest, Sha256};

    let quote = "产物原文 <b>retained source</b>";
    let content = raw_fixture("owner-artifact");
    let version = format!("{:x}", Sha256::digest(content.as_bytes()));
    let citation = json!({
        "action":"record","revision":0,"kind":"observation","text":quote,
        "sources":[{"kind":"artifact","id":"owner-artifact","version":version,"quote":quote}],
    });
    let body = citation.to_string();
    let wrong_conversation = "/api/v4/conversations/owner-unrelated-conversation/working-facts";
    json_response(
        &request_with_body(address, "POST", wrong_conversation, None, &body),
        409,
    );
    let endpoint = "/api/v4/conversations/owner-conversation/working-facts";
    let recorded = json_response(
        &request_with_body(address, "POST", endpoint, None, &body),
        200,
    );
    let fact = &recorded["data"]["facts"][0];
    assert_eq!(fact["status"], "observed");
    assert_eq!(fact["sourceStates"], json!(["observed"]));
    assert_eq!(fact["sources"], citation["sources"]);
    let current = json_response(&get(address, endpoint), 200);
    assert_eq!(&current["data"]["facts"][0], fact);
    let consumers = json_response(&get(address, &format!("{endpoint}/consumers")), 200);
    assert_eq!(consumers["data"]["consumers"], json!([]));
}

fn verify_working_fact_criteria(address: SocketAddr) {
    let endpoint = "/api/v4/conversations/owner-conversation/working-facts";
    let post = |path, value: Value, status| {
        json_response(
            &request_with_body(address, "POST", path, None, &value.to_string()),
            status,
        )
    };
    let quote = "保留原始标题";
    let current_criteria = json!([{"id":"retain-title","kind":"requirement","text":quote}]);
    for (revision, review, target, target_kind) in [
        (
            1,
            "/api/v4/artifacts/owner-artifact/review",
            "owner-artifact",
            None,
        ),
        (
            2,
            "/api/v4/conversations/owner-conversation/turns/owner-source/review",
            "owner-source",
            Some("turn"),
        ),
    ] {
        let requirements = |revision, criteria| {
            let mut request = json!({
                "action":"requirements","requirementsRevision":revision,
                "objective":"Verify cited requirements","criteria":criteria,
            });
            if target_kind == Some("turn") {
                request["outputs"] = json!([]);
            }
            post(review, request, 200)
        };
        let first = requirements(0, current_criteria.clone());
        let digest = first["data"]["criteria"][0]["digest"].as_str().unwrap();
        let citation = |text: &str| {
            let mut source = json!({
                "kind":"criterion","id":target,"criterionId":"retain-title",
                "version":digest,"quote":text,
            });
            if let Some(kind) = target_kind {
                source["targetKind"] = json!(kind);
            }
            json!({
                "action":"record","revision":revision,"kind":"observation",
                "text":text,"sources":[source],
            })
        };
        post(endpoint, citation("原始标题"), 400);
        let accepted = post(endpoint, citation(quote), 200);
        let fact_id = &accepted["data"]["facts"][0]["id"];
        assert_eq!(accepted["data"]["facts"][0]["status"], "observed");

        let current_source_state = || {
            let facts = json_response(&get(address, endpoint), 200);
            let selected = facts["data"]["facts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| &row["id"] == fact_id)
                .unwrap();
            assert_eq!(selected["status"], "stale");
            selected["reasons"].clone()
        };
        requirements(1, json!([]));
        assert_eq!(current_source_state(), json!(["criterion_removed"]));
        let restored = requirements(2, current_criteria.clone());
        assert_ne!(restored["data"]["criteria"][0]["digest"], digest);
        assert_eq!(current_source_state(), json!(["source_version_changed"]));
    }
}

fn verify_review_fact_bindings(address: SocketAddr) {
    let endpoint = "/api/v4/conversations/owner-conversation/working-facts";
    let post = |path, body: &Value, status| {
        json_response(
            &request_with_body(address, "POST", path, None, &body.to_string()),
            status,
        )
    };
    let aggregate = json_response(&get(address, endpoint), 200);
    let fact = aggregate["data"]["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["sources"][0]["kind"] == "artifact")
        .unwrap();
    let binding = json!({"id":fact["id"],"revision":fact["revision"]});
    let reviews = [
        "/api/v4/artifacts/owner-artifact/review",
        "/api/v4/conversations/owner-conversation/turns/owner-source/review",
    ];

    for review in reviews {
        let current = json_response(&get(address, review), 200);
        let view = &current["data"];
        let criterion = &view["criteria"][0];
        let mut decision = json!({
            "action":"decision","requirementsRevision":view["requirementsRevision"],
            "decisionsRevision":view["decisionsRevision"],"criterionId":criterion["id"],
            "criterionDigest":criterion["digest"],"verdict":"pass",
            "note":"Compared the output with the quoted fact",
            "factBindings":[binding],
        });
        if review.contains("/artifacts/") {
            decision["artifactDigest"] = view["artifactDigest"].clone();
        } else {
            decision["outputBindings"] = json!([{
                "id":"answer","version":view["outputs"][0]["version"],
            }]);
        }
        let mut stale = decision.clone();
        stale["factBindings"][0]["revision"] = json!(99);
        post(review, &stale, 409);
        let mut duplicate = decision.clone();
        duplicate["factBindings"] = json!([binding, binding]);
        post(review, &duplicate, 400);

        let approved = post(review, &decision, 200);
        assert_eq!(approved["data"]["status"], "accepted");
        let accepted = &approved["data"]["criteria"][0];
        assert_eq!(
            accepted["evidence"]["factBindings"][0]["text"],
            fact["text"]
        );
        assert_eq!(accepted["factDependencies"][0]["status"], "current");
        decision["decisionsRevision"] = approved["data"]["decisionsRevision"].clone();
        decision.as_object_mut().unwrap().remove("factBindings");
        post(review, &decision, 400);
    }

    post(
        endpoint,
        &json!({
            "action":"correct","id":fact["id"],"revision":aggregate["data"]["revision"],
            "text":"Corrected by the owner","note":"Review basis changed",
        }),
        200,
    );
    for review in reviews {
        let current = json_response(&get(address, review), 200);
        assert_eq!(current["data"]["status"], "pending");
        let criterion = &current["data"]["criteria"][0];
        assert_eq!(criterion["state"], "stale");
        assert_eq!(criterion["factDependencies"][0]["status"], "changed");
        assert_eq!(
            criterion["evidence"]["factBindings"][0]["text"],
            fact["text"]
        );
    }
}

#[cfg(unix)]
fn seed_legacy_file_fact(root: &Path, storage: &StorageV2Client) -> PathBuf {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt;

    let conversation = "owner-sealed-files";
    seed_turn(storage, 1, conversation, "owned-seal-turn", "Archived read");
    let workspace = root.join("sealed-project");
    std::fs::create_dir(&workspace).unwrap();
    let meta = std::fs::metadata(&workspace).unwrap();
    let path = workspace.join("evidence.txt");
    let content = "Original sealed file";
    std::fs::write(&path, content).unwrap();
    let source = json!({
        "kind":"file","id":"archived-read","quote":content,"path":path,
        "version":format!("{:x}", Sha256::digest(content.as_bytes())),
    });
    let sorted: BTreeMap<_, _> = source.as_object().unwrap().iter().collect();
    let seal_key = format!("{:x}", Sha256::digest(serde_json::to_vec(&sorted).unwrap()));
    let request = json!({
        "user_id":1,"namespace":"working_facts_v1","working_facts_conversation_id":conversation,
        "key":format!("{:x}", Sha256::digest(serde_json::to_vec(&json!([1,null,conversation])).unwrap())),
        "expected_version":0,
        "value":{
            "owner":1,"tenant":null,"conversationId":conversation,
            "facts":{"archived-fact":{
                "id":"archived-fact","revision":1,"text":content,"active":true,"kind":"observation",
                "actor":"agent","subject":"archived-task","producerTaskId":"archived-task",
                "createdAt":1000,"updatedAt":1000,"note":"","sources":[source],
            }},
            "_fileSources":{(seal_key):{
                "root":workspace,"rootIdentity":[meta.dev(),meta.ino()],"path":path,
                "taskId":"archived-task","callId":"archived-file-call",
            }},
        }
    });
    let saved = storage
        .command(
            "record.put",
            request.as_object(),
            Some("native-legacy-sealed-file-fixture"),
            None,
        )
        .unwrap();
    assert_eq!(saved["version"], 1);
    path
}

#[cfg(unix)]
fn verify_legacy_file_fact(address: SocketAddr, path: &Path) {
    let endpoint = "/api/v4/conversations/owner-sealed-files/working-facts";
    let current = || json_response(&get(address, endpoint), 200);
    let first = current();
    assert_eq!(first["data"]["facts"][0]["status"], "observed");
    let source = &first["data"]["facts"][0]["sources"][0];
    let reuse = json!({
        "action":"record","revision":1,"kind":"observation","text":source["quote"],"sources":[source],
    });
    let committed = json_response(
        &request_with_body(address, "POST", endpoint, None, &reuse.to_string()),
        200,
    );
    assert_eq!(committed["data"]["facts"][0]["status"], "observed");
    std::fs::write(path, "Changed sealed file").unwrap();
    let changed = current();
    assert_eq!(changed["data"]["facts"].as_array().unwrap().len(), 2);
    assert!(changed["data"]["facts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|fact| fact["status"] == "stale"));
}

/// Make the selected binary visible after the child server isolates HOME.
pub(super) fn managed_browser_fixture(root: &Path, browser: Option<&Path>) -> PathBuf {
    let browser_cache = root.join("managed-browser-cache");
    if let Some(browser) = browser {
        let installed =
            browser_cache.join("chromium_headless_shell-fixture/chrome-headless-shell-linux64");
        std::fs::create_dir_all(&installed).unwrap();
        std::os::unix::fs::symlink(
            browser.canonicalize().unwrap(),
            installed.join("chrome-headless-shell"),
        )
        .unwrap();
    }
    browser_cache
}

fn verify_reads(
    root: PathBuf,
    owner: Value,
    foreign: Value,
    browser: Option<&Path>,
    _storage: &StorageV2Client,
) {
    #[cfg(unix)]
    let sealed_file = seed_legacy_file_fact(&root, _storage);
    let browser_cache = managed_browser_fixture(&root, browser);
    let browser_env = |command: &mut Command| {
        command
            .env("PLAYWRIGHT_BROWSERS_PATH", &browser_cache)
            .env("TOFU_PROJECT_PATH", &browser_cache)
            .env(
                "PATH",
                if browser.is_some() {
                    "/usr/bin:/bin"
                } else {
                    ""
                },
            );
    };
    let server = start_server_at_connection(root, owner, |_, command| browser_env(command));
    let other = start_server_at_connection(
        scratch(&format!("{}-foreign-artifacts", server.address.port())),
        foreign,
        |_, cmd| {
            browser_env(cmd);
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    verify_working_fact_citation(server.address);
    verify_working_fact_criteria(server.address);
    verify_review_fact_bindings(server.address);
    #[cfg(unix)]
    verify_legacy_file_fact(server.address, &sealed_file);
    let private_files = json_response(
        &get(
            server.address,
            "/api/v4/artifacts?conv=owner-unrelated-conversation",
        ),
        200,
    );
    assert_eq!(private_files["data"]["count"], 0);
    assert_eq!(private_files["data"]["artifacts"], json!([]));
    let published = "/api/artifacts/issued-text-file";
    let origin = "/api/response-assets/artifacts/issued-text-file?conversationId=owner-unrelated-conversation";
    assert_eq!(
        json_response(&get(server.address, origin), 200),
        json!({"artifactId":"issued-text-file"})
    );
    for path in [
        format!("{published}/download"),
        format!("{origin}&download=1"),
    ] {
        let response = get(server.address, &path);
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(headers.contains("content-type: text/plain"));
        assert!(headers.contains("content-disposition: attachment; filename=\"retained.txt\""));
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        assert_eq!(body, RESPONSE_TEXT);
        let head = request_with_token(server.address, "HEAD", &path, None);
        let (headers, body) = head.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(headers.contains(&format!("content-length: {}", RESPONSE_TEXT.len())));
        assert!(body.is_empty());
        json_response(
            &request_with_token(other.address, "GET", &path, Some(OTHER_KEY)),
            404,
        );
    }
    let binary = "/api/artifacts/issued-binary-file";
    let binary_origin =
        "/api/response-assets/artifacts/issued-binary-file?conversationId=owner-unrelated-conversation";
    for path in [
        format!("{binary}/download"),
        format!("{binary_origin}&download=1"),
    ] {
        for method in ["GET", "HEAD"] {
            let response = request_with_body_bytes(server.address, method, &path, None, "");
            let end = response
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap();
            let headers = std::str::from_utf8(&response[..end]).unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
            assert!(headers.contains("content-type: application/vnd.openxmlformats-officedocument.wordprocessingml.document"));
            assert!(headers.contains("content-disposition: attachment; filename=\"retained.docx\""));
            assert!(headers.contains("cache-control: private, no-store"));
            assert!(headers.contains("x-content-type-options: nosniff"));
            assert!(headers.contains(&format!("content-length: {}", RESPONSE_ATTACHMENT.len())));
            assert_eq!(
                &response[end + 4..],
                if method == "GET" {
                    RESPONSE_ATTACHMENT
                } else {
                    &[]
                }
            );
        }
        json_response(
            &request_with_token(other.address, "GET", &path, Some(OTHER_KEY)),
            404,
        );
    }
    assert_eq!(
        json_response(&get(server.address, binary_origin), 200),
        json!({"artifactId":"issued-binary-file"}),
    );
    for path in [
        format!("{binary}/raw"), format!("{binary}/view"), format!("{binary}/export"),
        "/api/artifacts/corrupt-binary-file/download".into(),
        "/api/response-assets/artifacts/issued-binary-file?conversationId=owner-conversation&download=1".into(),
    ] {
        json_response(&get(server.address, &path), 404);
    }
    verify_active_response_downloads(server.address, other.address);
    let markdown = get(
        server.address,
        "/api/artifacts/issued-markdown-file/download",
    );
    let (headers, body) = markdown.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{markdown}");
    assert!(headers.contains("content-type: text/markdown"));
    assert_eq!(body, "# Retained Markdown\n");
    let raw = get(server.address, &format!("{published}/raw"));
    assert_eq!(raw.split_once("\r\n\r\n").unwrap().1, RESPONSE_TEXT);
    for path in [
        "/api/artifacts/corrupt-text-file/download",
        "/api/artifacts/corrupt-text-file/raw",
        "/api/artifacts/foreign-receipt-text/download",
        "/api/response-assets/artifacts/issued-text-file?conversationId=owner-conversation&download=1",
    ] {
        json_response(&get(server.address, path), 404);
    }
    for (address, token, conversation, artifact, foreign_conversation, foreign_artifact) in [
        (
            server.address,
            None,
            "owner-conversation",
            "owner-artifact",
            "foreign-conversation",
            "foreign-artifact",
        ),
        (
            other.address,
            Some(OTHER_KEY),
            "foreign-conversation",
            "foreign-artifact",
            "owner-conversation",
            "owner-artifact",
        ),
    ] {
        let read = |path: &str| request_with_token(address, "GET", path, token);
        for path in [
            format!("{ARTIFACTS}?limit=1"),
            format!("{ARTIFACTS}?conv={conversation}"),
        ] {
            let listing = json_response(&read(&path), 200);
            assert_eq!(listing["data"]["count"], 1, "{listing}");
            assert_eq!(listing["data"]["artifacts"][0]["id"], artifact);
            assert!(listing["data"]["artifacts"][0].get("content").is_none());
        }
        let detail = json_response(&read(&format!("{ARTIFACTS}/{artifact}")), 200);
        assert_eq!(detail["data"]["id"], artifact);
        assert_eq!(detail["data"]["conv_id"], conversation);
        assert!(detail["data"].get("content").is_none());
        let view_path = format!("/api/artifacts/{artifact}/view");
        let view = read(&view_path);
        let (headers, rendered) = view.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{view}");
        assert!(headers.contains("content-type: text/html; charset=utf-8"));
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        assert!(headers.contains("frame-ancestors 'self'"));
        assert!(headers.contains("script-src 'none'"));
        assert!(rendered.starts_with("<!doctype html>"), "{rendered}");
        if fixture_format(artifact) == "markdown" {
            assert!(rendered.contains("产物原文 &lt;b&gt;retained source&lt;/b&gt;"));
        } else {
            assert!(rendered.contains("<h1>产物 HTML preview</h1>"));
            assert!(!rendered.contains("ignored preview script"));
        }
        let view_head = request_with_token(address, "HEAD", &view_path, token);
        let (headers, body) = view_head.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{view_head}");
        assert!(headers.contains(&format!("content-length: {}", rendered.len())));
        assert!(body.is_empty());
        json_response(
            &read(&format!("/api/artifacts/{foreign_artifact}/view")),
            404,
        );
        let raw = read(&format!("/api/artifacts/{artifact}/raw"));
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{raw}");
        assert!(headers.contains("content-type: text/plain; charset=utf-8"));
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        let expected = raw_fixture(artifact);
        assert_eq!(body, expected);

        let export = format!("/api/artifacts/{artifact}/export");
        // Both GET and HEAD render the PDF before sending response headers.
        let export_request = |method: &str, path: &str| {
            request_with_body_bytes_timeout(
                address,
                method,
                path,
                token,
                "",
                tofu_browser::pdf_print::PRINT_TIMEOUT + HTTP_RESPONSE_TIMEOUT,
            )
        };
        if browser.is_some() {
            let response = export_request("GET", &format!("{export}?format=pdf"));
            let header_end = response
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n")
                .unwrap();
            let headers = std::str::from_utf8(&response[..header_end]).unwrap();
            let pdf = &response[header_end + 4..];
            assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
            assert!(headers.contains("content-type: application/pdf"));
            assert!(headers.contains("cache-control: private, no-store"));
            assert!(headers.contains("x-content-type-options: nosniff"));
            assert!(headers.contains(&format!("attachment; filename=\"{artifact}.pdf\"")));
            assert!(headers.contains(&format!("content-length: {}", pdf.len())));
            assert!(pdf.starts_with(b"%PDF-"));
            let output = browser_cache.join(format!("{artifact}.pdf"));
            std::fs::write(&output, pdf).unwrap();
            let parsed = Command::new("pdftotext")
                .arg(output)
                .arg("-")
                .output()
                .unwrap();
            assert!(parsed.status.success());
            let text = String::from_utf8(parsed.stdout).unwrap();
            if fixture_format(artifact) == "html" {
                assert!(text.contains("preview"), "{text}");
            } else {
                assert!(text.contains("retained source"), "{text}");
            }
        } else {
            for path in [export.clone(), format!("{export}?format=pdf")] {
                let error = json_response(&read(&path), 503);
                assert_eq!(error["error"], "pdf_render_failed");
            }
        }
        let unsupported = json_response(&read(&format!("{export}?format=json")), 400);
        assert_eq!(unsupported["error"], "unsupported export format: json");
        let head = export_request("HEAD", &export);
        let head = String::from_utf8_lossy(&head);
        let (headers, body) = head.split_once("\r\n\r\n").unwrap();
        let expected_status = if browser.is_some() { "200" } else { "503" };
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {expected_status} ")),
            "{head}"
        );
        assert!(body.is_empty());
        json_response(
            &read(&format!(
                "/api/artifacts/{foreign_artifact}/export?format=pdf"
            )),
            404,
        );

        let alias = format!("/api/response-assets/artifacts/{artifact}");
        let origin = format!(
            "{alias}?conversationId={}",
            conversation.replace('-', "%2D")
        );
        let approval = read(&origin);
        let (headers, _) = approval.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        assert_eq!(
            json_response(&approval, 200),
            json!({"artifactId":artifact})
        );
        let prior = request_with_token(address, "HEAD", &origin, token);
        let (headers, body) = prior.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{prior}");
        assert!(body.is_empty());

        let wrong_origin = conversation.replace("-conversation", "-unrelated-conversation");
        for path in [
            alias.clone(),
            format!("{alias}?conversationId="),
            format!("{alias}?conversation_id={conversation}"),
            format!("{alias}?conversationId={wrong_origin}"),
            format!("{alias}?conversationId={wrong_origin}&download=1"),
            format!("/api/response-assets/artifacts/{foreign_artifact}?conversationId={foreign_conversation}"),
        ] {
            json_response(&read(&path), 404);
        }

        let delivered = read(&format!("{origin}&download=1"));
        let (headers, bytes) = delivered.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{delivered}");
        assert!(headers.contains("content-disposition: attachment"));
        assert!(headers.contains("cache-control: private, no-store"));
        assert_eq!(bytes, expected);
        if fixture_format(artifact) == "html" {
            assert!(headers.contains("content-type: text/plain"));
            let original = read(&format!("{origin}&download=&interactive=1"));
            let (headers, bytes) = original.split_once("\r\n\r\n").unwrap();
            assert!(headers.contains("content-type: text/html"));
            assert!(headers.contains("warning: 299 tofu "));
            assert_eq!(bytes, expected);
        }

        let download_path = format!("/api/artifacts/{artifact}/download");
        let download = read(&download_path);
        let (headers, body) = download.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{download}");
        assert_eq!(body, expected);
        assert!(headers.contains("cache-control: private, no-store"));
        assert!(headers.contains("x-content-type-options: nosniff"));
        assert!(headers.contains("default-src 'none'; sandbox"));
        assert!(!headers.contains("warning:"));
        if fixture_format(artifact) == "html" {
            assert!(headers.contains("content-type: text/plain"));
            assert!(headers.contains(&format!("attachment; filename=\"{artifact}.txt\"")));
            let interactive = read(&format!("{download_path}?interactive=1"));
            let (headers, body) = interactive.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 "), "{interactive}");
            assert!(headers.contains("content-type: text/html"));
            assert!(headers.contains(&format!("attachment; filename=\"{artifact}\"")));
            assert!(headers.contains("warning: 299 tofu "));
            assert_eq!(body, expected);
            let inert = read(&format!("{download_path}?interactive=true"));
            assert!(inert.contains("content-type: text/plain"));
            assert!(!inert.contains("warning:"));
        } else {
            assert!(headers.contains("content-type: text/markdown"));
            assert!(headers.contains(&format!("attachment; filename=\"{artifact}\"")));
        }
        let head_download = request_with_token(address, "HEAD", &download_path, token);
        let (headers, body) = head_download.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{head_download}");
        assert!(headers.contains(&format!("content-length: {}", expected.len())));
        assert!(body.is_empty());
        json_response(
            &read(&format!("/api/artifacts/{foreign_artifact}/download")),
            404,
        );

        let head = request_with_token(
            address,
            "HEAD",
            &format!("/api/artifacts/{artifact}/raw"),
            token,
        );
        let (headers, body) = head.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(headers.contains(&format!("content-length: {}", expected.len())));
        assert!(body.is_empty());
        json_response(
            &read(&format!("/api/artifacts/{foreign_artifact}/raw")),
            404,
        );
        json_response(&read(&format!("{ARTIFACTS}/{foreign_artifact}")), 404);
        json_response(
            &read(&format!("{ARTIFACTS}?conv={foreign_conversation}")),
            404,
        );
    }
}

#[test]
fn sqlite_artifact_claim_survives_turn_removal_and_rejects_reused_conversations() {
    let root = scratch("artifact-owner-reused-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|op, body, id| sidecar.seed(op, body, id));
    let owner = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut foreign = owner.clone();
    foreign["ownerId"] = json!(2);
    let owner_storage = fixture_storage(&root, 1, &owner);
    let foreign_storage = fixture_storage(&root, 2, &foreign);
    let conversation = "shared-historical-conversation-id";
    let markdown = format!(
        "```markdown\n# Same source title\n{}```",
        "Retained artifact body.\n".repeat(90)
    );
    seed_turn(
        &owner_storage,
        1,
        conversation,
        "previous-owner-source",
        &markdown,
    );

    let server = start_server_at_connection(root, owner, |_, _| {});
    let other = start_server_at_connection(
        scratch(&format!(
            "{}-reused-artifact-conversation",
            server.address.port()
        )),
        foreign,
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let scan = |address, token| {
        let response = request_with_body(
            address,
            "POST",
            &format!("{ARTIFACTS}/scan"),
            token,
            &json!({"conv_id":conversation}).to_string(),
        );
        let data = json_response(&response, 200)["data"].clone();
        assert_eq!(data["created"], 1, "{data}");
        data["artifacts"][0]["id"].as_str().unwrap().to_owned()
    };
    let original = scan(server.address, None);
    assert_eq!(scan(server.address, None), original);

    let previous_uri = format!("{ARTIFACTS}/{original}");
    let read_foreign = |uri: &str| request_with_token(other.address, "GET", uri, Some(OTHER_KEY));
    json_response(&read_foreign(&previous_uri), 404);

    let deleted = sidecar.seed(
        "turn.delete",
        json!({
            "user_id":1,"conversation_id":conversation,"turn_ids":["previous-owner-source"],
        }),
        "delete-original-artifact-source",
    );
    assert_eq!(deleted["deletedTurnIds"], json!(["previous-owner-source"]));
    json_response(&get(server.address, &previous_uri), 200);

    let purged = sidecar.seed(
        "conversation.purge",
        json!({
            "user_id":1,"conv_id":conversation
        }),
        "purge-original-artifact-conversation",
    );
    assert_eq!(purged["purged"], true);
    json_response(&get(server.address, &previous_uri), 404);

    seed_turn(
        &foreign_storage,
        2,
        conversation,
        "replacement-owner-source",
        &markdown,
    );
    let replacement = scan(other.address, Some(OTHER_KEY));
    assert_ne!(original, replacement, "dedup crossed artifact owners");
    let replacement_uri = format!("{ARTIFACTS}/{replacement}");
    json_response(&read_foreign(&previous_uri), 404);
    for action in ["raw", "view", "download", "export"] {
        json_response(
            &read_foreign(&format!("/api/artifacts/{original}/{action}")),
            404,
        );
    }
    for mode in ["", "&download=1"] {
        let old = format!(
            "/api/response-assets/artifacts/{original}?conversationId={conversation}{mode}"
        );
        json_response(&read_foreign(&old), 404);
        json_response(&get(server.address, &old), 404);
    }
    let replacement_alias =
        format!("/api/response-assets/artifacts/{replacement}?conversationId={conversation}");
    assert_eq!(
        json_response(&read_foreign(&replacement_alias), 200),
        json!({"artifactId":replacement})
    );
    json_response(&read_foreign(&replacement_uri), 200);
    json_response(&get(server.address, &replacement_uri), 404);
    let hidden_content = foreign_storage
        .query(
            "artifact.get",
            json!({
                "artifact_id":original,"include_content":true,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(hidden_content, Value::Null);
    let wrong_scope = foreign_storage
        .query(
            "artifact.get",
            json!({"user_id":1,"artifact_id":original,"include_content":true}).as_object(),
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(wrong_scope.code, "database_forbidden");
    let library = json_response(&read_foreign(&format!("{ARTIFACTS}?limit=1")), 200);
    assert_eq!(library["data"]["artifacts"][0]["id"], replacement);
}

#[test]
fn artifact_text_delivery_requires_an_active_conversation_and_inline_text() {
    let root = scratch("artifact-raw-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database));
    let connection =
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1});
    let storage = fixture_storage(&root, 1, &connection);
    seed_turn(
        &storage,
        1,
        "valid-parent",
        "valid-source",
        "Artifact source",
    );
    for (id, conversation, source) in [
        ("orphan-artifact", "unavailable-parent", "inline_fence"),
        ("published-file-artifact", "valid-parent", "response_file"),
        ("published-asset-artifact", "valid-parent", "response_asset"),
    ] {
        let receipt = storage
            .command(
                "artifact.create",
                json!({
                    "artifact_id":id,"conv_id":conversation,"source":source,"format":"markdown",
                    "title":id,"content":raw_fixture(id),"created_at":1000,
                })
                .as_object(),
                Some(id),
                None,
            )
            .unwrap();
        assert_eq!(receipt["artifact"]["id"], id);
    }
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><title>Preview</title><script>/* ignored SVG script */</script></svg>"#;
    let receipt = storage.command(
        "artifact.create",
        json!({
            "artifact_id":"inline-svg-artifact","conv_id":"valid-parent","source":"inline_fence",
            "format":"svg","title":"SVG Preview","content":svg,"created_at":1000,
        })
        .as_object(),
        Some("inline-svg-artifact"),
        None,
    ).unwrap();
    assert_eq!(receipt["artifact"]["id"], "inline-svg-artifact");
    let server = start_server_at_connection(root, connection, |_, _| {});
    for id in [
        "orphan-artifact",
        "published-file-artifact",
        "published-asset-artifact",
    ] {
        let origin = if id == "orphan-artifact" {
            "unavailable-parent"
        } else {
            "valid-parent"
        };
        for mode in ["", "&download=1"] {
            let path = format!("/api/response-assets/artifacts/{id}?conversationId={origin}{mode}");
            json_response(&get(server.address, &path), 404);
        }
        for action in ["raw", "view", "download", "export"] {
            json_response(
                &get(server.address, &format!("/api/artifacts/{id}/{action}")),
                404,
            );
        }
    }
    let svg = get(server.address, "/api/artifacts/inline-svg-artifact/view");
    let (headers, view) = svg.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{svg}");
    assert!(headers.contains("script-src 'none'"));
    assert!(view.contains("<svg xmlns="));
    assert!(view.contains("<title>Preview</title>"));
    assert!(!view.contains("ignored SVG script"));
    let download = get(
        server.address,
        "/api/artifacts/inline-svg-artifact/download",
    );
    let (headers, body) = download.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{download}");
    assert!(headers.contains("content-type: text/plain"));
    assert!(headers.contains("attachment; filename=\"SVG Preview.txt\""));
    assert!(body.contains("ignored SVG script"));
    let interactive = get(
        server.address,
        "/api/artifacts/inline-svg-artifact/download?interactive=1",
    );
    let (headers, original) = interactive.split_once("\r\n\r\n").unwrap();
    assert!(headers.contains("content-type: image/svg+xml"));
    assert!(headers.contains("warning: 299 tofu "));
    assert_eq!(original, body);
}
