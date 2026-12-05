//! Editor element inventory from an owned and persisted v2 PPTD deck.
use super::knowledge_batch_upload::json_response;
use super::*;

const PAGE: &str = "/api/v4/slides/fixture-deck/pages/2/elements";

fn materialize_deck(root: &Path) {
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
    std::fs::write(deck.join("pages/08.page"), "elements: []\n").unwrap();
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
    let connection = json!({
        "host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1,
    });
    materialize_deck(&root);
    let server = start_server_at_connection(root, connection, |_, _| {});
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
}
