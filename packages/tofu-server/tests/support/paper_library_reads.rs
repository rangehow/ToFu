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
    let pins = inputs(json!({"arxiv_ids":[OWNED_ARXIV_ID, FOREIGN_ARXIV_ID], "max_text_chars":4,"user_id":1}))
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
    assert!(inputs(json!({"arxiv_ids":[OWNED_ARXIV_ID],"max_text_chars":6_001,"user_id":1})).is_err());
    assert!(inputs(json!({"arxiv_ids":vec![OWNED_ARXIV_ID; 41],"user_id":1})).is_err());
    if sqlite {
        let refusal =
            inputs(json!({"arxiv_ids":[OWNED_ARXIV_ID],"max_text_chars":4,"tenant_id":"other"}))
                .unwrap_err();
        assert_eq!(refusal.code, "database_forbidden");
    }
}
