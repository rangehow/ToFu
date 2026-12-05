//! Verify retained paper library reads and survey input projection through both authorities.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{
    read_connection_file, ClientConfig, KnownCredentialRedactor, StorageV2Client,
};

const OWNED_TEXT: &str = "古paper evidence";
const FOREIGN_TEXT: &str = "private foreign evidence";
const OWNED_ARXIV_ID: &str = "2210.00471";
const FOREIGN_ARXIV_ID: &str = "2210.00472";
const LIBRARY: &str = "/api/v4/paper/library";

#[test]
fn paper_reader_and_survey_inputs_from_sqlite() {
    let root = scratch("paper-reads-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    sidecar.seed("paper.library.put", paper(1), "seed-owned-paper");
    sidecar.seed("paper.library.put", paper(2), "seed-foreign-paper");
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        true,
    );
}

#[test]
fn paper_reader_and_survey_inputs_from_tofu_db() {
    let root = scratch("paper-reads-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_database(Some(database.clone()));
    let foreign = authority_with_owner(Some(database), 2);
    for (owner_id, endpoint) in [(1, &owner), (2, &foreign)] {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            endpoint.port,
            TOKEN.as_bytes(),
            owner_id,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
            .command(
                "paper.library.put",
                paper(owner_id).as_object(),
                Some("seed-paper"),
                None,
            )
            .unwrap();
    }
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1,
        }),
        false,
    );
}

fn paper(owner: u64) -> Value {
    let (id, arxiv, text) = if owner == 1 {
        ("owner-paper", OWNED_ARXIV_ID, OWNED_TEXT)
    } else {
        ("foreign-paper", FOREIGN_ARXIV_ID, FOREIGN_TEXT)
    };
    json!({
        "id":id,"user_id":owner,"arxiv_id":arxiv,"title":id,"paper_hash":"a".repeat(64),
        "parsed_text":text,"parser_version":"fixture","page_count":1,"created_at":1,"updated_at":1,
        "babel_cache":"{\"legacy\":\"retired reader field\"}",
    })
}

fn verify(root: PathBuf, connection: Value, sqlite: bool) {
    let file = root.join("paper-storage.json");
    std::fs::write(&file, connection.to_string()).unwrap();
    let client = StorageV2Client::new(read_connection_file(&file).unwrap()).unwrap();
    let server = start_server_at_connection(root, connection, |_, _| {});
    let detail = json_response(&get(server.address, &format!("{LIBRARY}/owner-paper")), 200);
    assert_eq!(detail["data"]["paper"]["parsedText"], OWNED_TEXT);
    assert!(detail["data"]["paper"].get("babelCache").is_none());
    json_response(
        &get(
            server.address,
            &format!("{LIBRARY}/foreign-paper?user_id=2"),
        ),
        404,
    );
    for path in [LIBRARY.to_owned(), format!("{LIBRARY}/summaries")] {
        let data = json_response(&get(server.address, &path), 200);
        let papers = data["data"]["papers"].as_array().unwrap();
        assert_eq!(papers.len(), 1);
        assert_eq!(papers[0]["id"], "owner-paper");
    }
    let inputs =
        |payload: Value| client.query("paper.library.inputs", payload.as_object(), None, None);
    let pins = inputs(
        json!({"arxiv_ids":[OWNED_ARXIV_ID, FOREIGN_ARXIV_ID], "max_text_chars":4,"user_id":1}),
    )
    .unwrap();
    let pins = pins.as_array().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0]["id"], "owner-paper");
    assert_eq!(pins[0]["parsedText"], "古pap");
    assert_eq!(pins[0]["parsedTextLength"], OWNED_TEXT.chars().count());
    let detail = client
        .query(
            "paper.library.get",
            json!({"id":"owner-paper","user_id":1}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(detail["parsedText"], OWNED_TEXT);
    assert!(
        inputs(json!({"arxiv_ids":[FOREIGN_ARXIV_ID],"max_text_chars":4,"user_id":2})).is_err()
    );
    assert!(
        inputs(json!({"arxiv_ids":[OWNED_ARXIV_ID],"max_text_chars":6_001,"user_id":1})).is_err()
    );
    assert!(inputs(json!({"arxiv_ids":vec![OWNED_ARXIV_ID; 41],"user_id":1})).is_err());
    if sqlite {
        let refusal =
            inputs(json!({"arxiv_ids":[OWNED_ARXIV_ID],"max_text_chars":4,"tenant_id":"other"}))
                .unwrap_err();
        assert_eq!(refusal.code, "database_forbidden");
    }

    let editable_id = "纸".repeat(80);
    let editable = format!("{LIBRARY}/{}", "%E7%BA%B8".repeat(80));
    let put =
        |body: Value| request_with_body(server.address, "PUT", &editable, None, &body.to_string());
    let view = || json_response(&get(server.address, &editable), 200)["data"]["paper"].clone();
    let original = json_response(
        &put(json!({
            "arxivId":"2601.00689","title":"Original title","parsedText":"Retained text","pageCount":2,
            "createdAt":42,"user_id":2
        })),
        200,
    );
    assert_eq!(original["data"]["id"], editable_id);
    let saved = view();
    assert_eq!(saved["createdAt"], 42);
    assert_eq!(saved["parsedText"], "Retained text");
    assert_eq!(saved["pageCount"], 2);
    json_response(&put(json!({"title":"Renamed title","createdAt":91})), 200);
    let renamed = view();
    assert_eq!(renamed["title"], "Renamed title");
    assert_eq!(renamed["createdAt"], 42);
    assert_eq!(renamed["parsedText"], "Retained text");
    if sqlite {
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        for (command, payload) in [
            ("paper.library.put", paper(2)),
            (
                "paper.library.delete",
                json!({"user_id":2,"id":"foreign-paper"}),
            ),
            (
                "paper.library.delete",
                json!({"user_id":1,"id":editable_id,"tenant_id":"foreign"}),
            ),
        ] {
            let error = client
                .command(
                    command,
                    payload.as_object(),
                    Some("forged-paper-write"),
                    None,
                )
                .unwrap_err();
            assert_eq!(error.code, "database_forbidden", "{command}");
        }
    }
    json_response(&request(server.address, "DELETE", &editable), 200);
    json_response(&request(server.address, "DELETE", &editable), 404);
    json_response(&get(server.address, &editable), 404);
    json_response(
        &request(
            server.address,
            "DELETE",
            &format!("{LIBRARY}/foreign-paper"),
        ),
        404,
    );
    let untouched = json_response(&get(server.address, &format!("{LIBRARY}/owner-paper")), 200);
    assert_eq!(untouched["data"]["paper"]["parsedText"], OWNED_TEXT);

    let upload = || {
        let pdf = include_bytes!(
            "../../../../tests/fixtures/golden_documents/inputs/synthetic/pdf_bounded_pages.pdf"
        );
        json_response(
            &knowledge_batch_upload::multipart(
                &server,
                "/api/paper/upload",
                &[
                    ("file", "uploaded-paper.pdf", pdf),
                    ("paper_id", "id.txt", b"browser-upload-fixture"),
                ],
            ),
            200,
        )
    };
    let uploaded = upload();
    assert_eq!(uploaded["ok"], true);
    assert_eq!(uploaded["id"], "browser-upload-fixture");
    assert!(uploaded["total_pages"]
        .as_u64()
        .is_some_and(|pages| pages > 0));
    let upload_path = format!("{LIBRARY}/browser-upload-fixture");
    let stored = json_response(&get(server.address, &upload_path), 200);
    let stored = &stored["data"]["paper"];
    assert_eq!(stored["pdfFilename"], uploaded["filename"]);
    assert_eq!(stored["pageCount"], uploaded["total_pages"]);
    assert_eq!(stored["parsedText"], uploaded["parsed_text"]);
    let created_at = stored["createdAt"].clone();
    json_response(
        &request_with_body(
            server.address,
            "PUT",
            &upload_path,
            None,
            r#"{"title":"Reader annotation","qaHistory":[{"question":"Is the upload durable?"}]}"#,
        ),
        200,
    );
    assert_eq!(upload()["id"], "browser-upload-fixture");
    let after_retry = json_response(&get(server.address, &upload_path), 200);
    let paper = &after_retry["data"]["paper"];
    assert_eq!(paper["createdAt"], created_at);
    assert_eq!(paper["title"], "Reader annotation");
    assert_eq!(paper["qaHistory"][0]["question"], "Is the upload durable?");
}
