//! Public multipart library upload over authenticated native storage.
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

pub(super) const OTHER_KEY: &str = "tofu_live_knowledge_batch_other_fixture";
const LIBRARY: &str = "/api/v4/knowledge/documents";
const COMPOSER: &str = "/api/v4/media/attachments";

#[test]
fn uploads_knowledge_batch_through_tofu_db() {
    let root = scratch("knowledge-batch-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_database(Some(database.clone()));
    let other = authority_with_owner(Some(database), 2);
    let client = StorageV2Client::new(ClientConfig::new(
        "127.0.0.1",
        other.port,
        TOKEN.as_bytes(),
        2,
        Some(1),
    ))
    .unwrap();
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    seed_other(|operation, body, id| {
        client
            .command(operation, body.as_object(), Some(id), None)
            .unwrap()
    });
    verify_batch(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        json!({"host":"127.0.0.1","port":other.port,"token":TOKEN,"ownerId":2,"tenantId":1}),
    );
}

#[test]
fn uploads_knowledge_batch_through_sqlite() {
    let root = scratch("knowledge-batch-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|operation, body, id| sidecar.seed(operation, body, id));
    let mut other = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let owner = other.clone();
    other["ownerId"] = json!(2);
    verify_batch(root, owner, other);
}

pub(super) fn seed_other(seed: impl Fn(&str, Value, &str) -> Value) {
    let account = seed(
        "tenant.user.create",
        json!({
            "user_id":"other-library-owner", "email":"other-library@example.test", "password_hash":"fixture",
            "display_name":"Other library owner", "role":"user", "created_at":100,
        }),
        "other-library-owner",
    );
    assert_eq!(account["owner_user_id"], 2);
    seed(
        "credential.create",
        json!({
            "owner_user_id":2,"tenant_id":"","credential_id":"other-library-key",
            "account_user_id":"other-library-owner","name":"Library fixture","prefix":"tofu_live_",
            "secret_hash":format!("{:x}",Sha256::digest(OTHER_KEY)),
            "scopes":["conversations"],"rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":100.0,
        }),
        "other-library-key",
    );
}

pub(super) fn multipart(
    server: &RunningServer,
    path: &str,
    files: &[(&str, &str, &[u8])],
) -> String {
    multipart_with_token(server, path, files, None)
}

fn multipart_with_token(
    server: &RunningServer,
    path: &str,
    files: &[(&str, &str, &[u8])],
    token: Option<&str>,
) -> String {
    let mut body = Vec::new();
    for (field, filename, bytes) in files {
        write!(body, "--library-fixture\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n\r\n").unwrap();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--library-fixture--\r\n");
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let authorization = token
        .map(|key| format!("Authorization: Bearer {key}\r\n"))
        .unwrap_or_default();
    write!(stream,
        "POST {path} HTTP/1.1\r\nHost: test\r\n{authorization}Content-Type: multipart/form-data; boundary=library-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()
    ).unwrap();
    stream.write_all(&body).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap_or_else(|error| {
        let filenames: Vec<_> = files.iter().map(|(_, filename, _)| *filename).collect();
        let status = response
            .lines()
            .next()
            .filter(|line| line.starts_with("HTTP/"))
            .unwrap_or("no response status");
        panic!(
            "read multipart response for {path} with files {filenames:?}, {status}, after {} bytes\n{error}",
            response.len()
        );
    });
    response
}

pub(super) fn json_response(response: &str, status: u16) -> Value {
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn assert_upload_size_limit(server: &RunningServer) {
    let max = 32 * 1024 * 1024;
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "POST {LIBRARY} HTTP/1.1\r\nHost: test\r\nContent-Type: multipart/form-data; boundary=test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", max + 1).unwrap();
    let part = vec![b' '; 1024 * 1024];
    for _ in 0..32 {
        stream.write_all(&part).unwrap();
    }
    stream.write_all(b"a").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    json_response(&response, 413);
}

fn verify_batch(root: PathBuf, connection: Value, other_connection: Value) {
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    assert_upload_size_limit(&server);
    let upload = |path, files: &[(&str, &str, &[u8])], status| {
        json_response(&multipart(&server, path, files), status)
    };
    upload(
        LIBRARY,
        &[("other", "ignored.txt", b"ignored".as_slice())],
        400,
    );
    let first = b"q,a\nWho?,red panda\n".as_slice();
    let second = b"These words belong to the other library source.".as_slice();
    let mixed = upload(
        LIBRARY,
        &[
            ("files", "report.csv", first),
            ("files", "opaque.pdf", b"%PDF-1.7".as_slice()),
            ("file", "duplicate.csv", first),
            ("files", "empty.txt", b"".as_slice()),
            ("files", "evidence.txt", second),
        ],
        200,
    );
    let indexed = mixed["data"]["indexed"].as_array().unwrap();
    assert_eq!(indexed.len(), 3);
    assert_eq!(indexed[0]["scope"], "library");
    assert_eq!(indexed[0]["duplicate"], false);
    assert_eq!(indexed[1]["id"], indexed[0]["id"]);
    assert_eq!(indexed[1]["duplicate"], true);
    assert_eq!(indexed[2]["name"], "evidence.txt");
    assert!(indexed[0].get("chunks").is_none());
    let errors = mixed["data"]["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0]["name"], "opaque.pdf");
    assert_eq!(errors[1]["name"], "empty.txt");
    assert_eq!(mixed["data"]["documents"].as_array().unwrap().len(), 2);
    let id = indexed[0]["id"].as_str().unwrap();
    let read = get(
        server.address,
        &format!("/api/v4/knowledge/documents/{id}/content"),
    );
    assert!(read.contains("red panda"), "{read}");
    let url = indexed[0]["sourceUrl"].as_str().unwrap();
    let download = get(server.address, &format!("{url}?download=1"));
    assert!(
        download.contains("attachment; filename=\"report.csv\""),
        "{download}"
    );
    assert_eq!(download.split_once("\r\n\r\n").unwrap().1.as_bytes(), first);

    let draft_text = b"Draft will become a library entry.".as_slice();
    let original = upload(COMPOSER, &[("file", "draft.txt", draft_text)], 200);
    let draft = original["data"]["attachment"]["attachmentId"]
        .as_str()
        .unwrap();
    let library = upload(LIBRARY, &[("files", "draft.txt", draft_text)], 200);
    assert_eq!(library["data"]["indexed"][0]["id"], draft);
    assert_eq!(library["data"]["indexed"][0]["scope"], "library");
    assert!(request(
        server.address,
        "DELETE",
        &format!("{COMPOSER}/{draft}?draft=1")
    )
    .starts_with("HTTP/1.1 409 "));

    let attached_text = b"Attachment will retain its link when shared with the library.".as_slice();
    let original = upload(COMPOSER, &[("file", "attached.txt", attached_text)], 200);
    let attached = original["data"]["attachment"]["attachmentId"]
        .as_str()
        .unwrap();
    let admitted = request_with_body(server.address, "POST", "/api/v4/conversations/library-source/turns", None,
        &json!({
            "commandId":"keep-attached-source","message":{"text":"","attachments":[{"attachmentId":attached,"kind":"document"}]},
            "conversation":{"allowCreate":true},"config":{"model":"gpt-4.1"},
        }).to_string());
    json_response(&admitted, 200);
    let library = upload(LIBRARY, &[("files", "attached.txt", attached_text)], 200);
    assert_eq!(library["data"]["indexed"][0]["id"], attached);
    assert_eq!(library["data"]["indexed"][0]["scope"], "shared");

    let simultaneous = || {
        json_response(
            &multipart(
                &server,
                LIBRARY,
                &[(
                    "files",
                    "parallel.txt",
                    b"Parallel indexing shares this immutable original.",
                )],
            ),
            200,
        )
    };
    let (left, right) = thread::scope(|scope| {
        let peer = scope.spawn(simultaneous);
        (simultaneous(), peer.join().unwrap())
    });
    assert_eq!(
        left["data"]["indexed"][0]["id"],
        right["data"]["indexed"][0]["id"]
    );
    assert_ne!(
        left["data"]["indexed"][0]["duplicate"],
        right["data"]["indexed"][0]["duplicate"]
    );
    let sources = server.data_dir.join("knowledge-files/1/sources");
    assert_eq!(std::fs::read_dir(&sources).unwrap().count(), 5);

    let other_root = scratch(&format!("{}-owner-two", server.address.port()));
    let other = start_server_at_connection(other_root, other_connection, |_, cmd| {
        cmd.env("TOFUDB_OWNER_ID", "2")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    assert!(
        request_with_token(other.address, "GET", url, Some(OTHER_KEY)).starts_with("HTTP/1.1 404 ")
    );
    let separate = json_response(
        &multipart_with_token(
            &other,
            LIBRARY,
            &[("files", "report.csv", first)],
            Some(OTHER_KEY),
        ),
        200,
    );
    assert_ne!(separate["data"]["indexed"][0]["id"], id);
    assert_eq!(separate["data"]["indexed"][0]["duplicate"], false);

    let search = |address, token, query| {
        request_with_body(
            address,
            "POST",
            "/api/v4/knowledge/search",
            token,
            &json!({"query": query, "limit": 4}).to_string(),
        )
    };
    let assert_evidence = |response: String, document_id: &str, excerpt: &str| {
        let response = json_response(&response, 200);
        assert_eq!(response["data"]["count"], 1, "{response}");
        let result = &response["data"]["results"][0];
        assert!(result["evidence_id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{document_id}:")));
        assert!(
            result["excerpt"].as_str().unwrap().contains(excerpt),
            "{result}"
        );
    };
    let other_id = separate["data"]["indexed"][0]["id"].as_str().unwrap();
    assert_evidence(search(server.address, None, "red panda"), id, "red panda");
    assert_evidence(
        search(other.address, Some(OTHER_KEY), "red panda"),
        other_id,
        "red panda",
    );
    assert_evidence(
        search(server.address, None, "retain its link"),
        attached,
        "retain its link",
    );
    assert_eq!(
        json_response(
            &search(other.address, Some(OTHER_KEY), "retain its link"),
            200
        )["data"]["count"],
        0
    );

    upload(
        COMPOSER,
        &[(
            "file",
            "private-preview.txt",
            b"Unpublished marmot reference.",
        )],
        200,
    );
    assert_eq!(
        json_response(&search(server.address, None, "marmot"), 200)["data"]["count"],
        0
    );
    json_response(
        &request(server.address, "DELETE", &format!("{LIBRARY}/{attached}")),
        200,
    );
    assert_eq!(
        json_response(&search(server.address, None, "retain its link"), 200)["data"]["count"],
        0
    );

    let private = start_server_at_connection(
        scratch(&format!("{}-private", server.address.port())),
        connection,
        |_, cmd| {
            cmd.env("TOFU_AUTH_MODE", "private");
        },
    );
    let refused = multipart(
        &private,
        LIBRARY,
        &[(
            "files",
            "private.txt",
            b"This unauthenticated write must fail.",
        )],
    );
    assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
    assert!(get(private.address, url).starts_with("HTTP/1.1 401 "));
    json_response(&search(private.address, None, "red panda"), 401);
    let original = sources.join(format!("{id}.source"));
    let outside = root.join("outside-source");
    std::fs::rename(original.clone(), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, original).unwrap();
    assert!(get(server.address, url).starts_with("HTTP/1.1 404 "));
}
