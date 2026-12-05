//! Editor element inventory from an owned and persisted v2 PPTD deck.
use super::knowledge_batch_upload::{json_response, seed_other, OTHER_KEY};
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const PAGE: &str = "/api/v4/slides/fixture-deck/pages/2/elements";

pub(super) fn materialize_deck(root: &Path) {
    let job = root.join("data/slides/jobs/fixture-deck");
    let deck = job.join("deck");
    std::fs::create_dir_all(deck.join("pages")).unwrap();
    std::fs::write(job.join("job.json"), r#"{"user_id":1,"state":"succeeded"}"#).unwrap();
    std::fs::write(
        deck.join("deck.pptd"),
        r#"
version: v2
size: [920, 520]
pages:
  - pages/08.page
  - pages/03.page
"#,
    )
    .unwrap();
    std::fs::write(
        deck.join("pages/08.page"),
        r#"
components:
  - componentId: outcome
    componentType: metric
    bounds: [40, 80, 500, 200]
    label: Completed
    value: "42"
"#,
    )
    .unwrap();
    std::fs::write(
        deck.join("pages/03.page"),
        r##"
elements:
  - elementId: heading
    elementType: text
    bounds: [20, 30, 500, 80]
    content:
      text: "<p>Quarterly <b>report</b></p>"
      fontSize: 34
      bold: false
      color: "#314258"
      align: center
      lineHeight: 1.5
  - elementId: asset
    elementType: image
    bounds: [100, 150, 530, 280]
    src: media/chart.png
"##,
    )
    .unwrap();
}

#[test]
fn native_slide_page_elements_reads_owned_pptd_on_sqlite() {
    let root = scratch("slide-page-elements-sqlite");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    seed_other(|operation, payload, command| sidecar.seed(operation, payload, command));
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    let mut other = connection.clone();
    other["ownerId"] = json!(2);
    verify_elements(root, connection, other);
}

#[test]
fn native_slide_page_elements_reads_owned_pptd_on_tofudb() {
    let root = scratch("slide-page-elements-tofudb");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_owner(Some(database.clone()), 1);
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
    seed_other(|operation, payload, command| {
        client
            .command(operation, payload.as_object(), Some(command), None)
            .unwrap()
    });
    let connection = |port, id| {
        json!({
            "host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":id,"tenantId":1,
        })
    };
    verify_elements(root, connection(owner.port, 1), connection(other.port, 2));
}

fn verify_elements(root: PathBuf, owner: Value, other: Value) {
    materialize_deck(&root);
    let server = start_server_at_connection(root.clone(), owner, |_, _| {});
    let result = json_response(&get(server.address, PAGE), 200);
    assert_eq!(
        result["data"],
        json!({
            "task_id":"fixture-deck","page":2,"width":920,"height":520,
            "elements":[
                {"elementId":"heading","elementType":"text","bounds":[20,30,500,80],"text":"Quarterly report",
                 "style":{"fontSize":34,"bold":false,"color":"#314258","align":"center"},"src":null},
                {"elementId":"asset","elementType":"image","bounds":[100,150,530,280],"text":"",
                 "style":{},"src":"media/chart.png"},
            ],
        })
    );
    let first = "/api/v4/slides/fixture-deck/pages/1/elements";
    let expanded = json_response(&get(server.address, first), 200);
    assert_eq!(
        expanded["data"]["elements"][0]["elementId"],
        "outcome--value"
    );
    assert_eq!(expanded["data"]["elements"][0]["text"], "42");
    assert_eq!(
        expanded["data"]["elements"][1]["elementId"],
        "outcome--label"
    );
    let head = request(server.address, "HEAD", PAGE);
    assert!(head.starts_with("HTTP/1.1 200 "));
    assert!(head.split_once("\r\n\r\n").unwrap().1.is_empty());
    let missing = "/api/v4/slides/fixture-deck/pages/3/elements";
    json_response(&get(server.address, missing), 404);
    drop(server);
    let other = start_server_at_connection(root, other, |_, cmd| {
        cmd.env("TOFUDB_OWNER_ID", "2")
            .env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(
        &request_with_token(other.address, "GET", PAGE, Some(OTHER_KEY)),
        404,
    );
}
