//! Public reads of persisted orchestration runs with legacy graph snapshots.

use super::{knowledge_batch_upload::json_response, *};

const TASKS: &str = "/api/v4/orchestrations/tasks";
const LEGACY: &str = "historical-layout-fixture-legacy";
const AUTHORED: &str = "historical-layout-fixture-authored";
const FOREIGN: &str = "historical-layout-fixture-other-owner";

#[test]
fn sqlite_reads_historical_orchestration_run_layout() {
    let root = scratch("sqlite-historical-orchestration-layout");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
        "backend":"sqlite","protocol":"storage.v1","ownerId":1});
    sql.seed(
        "orchestration.run.create",
        completed_run(2, FOREIGN, definition()),
        FOREIGN,
    );
    verify(root, connection, |payload, id| {
        sql.seed("orchestration.run.create", payload, id)
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a standalone tofu-db in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_reads_historical_orchestration_run_layout() {
    let root = scratch("tofudb-historical-orchestration-layout");
    let connection = |daemon: &RunningServer, owner| {
        json!({"host":"127.0.0.1",
        "port":daemon.address.port(),"token":TOKEN,"ownerId":owner,"tenantId":1})
    };
    {
        let daemon = start_native_authority_for_owner(&root, 2, false);
        let client = swarm_dispatch::connect_authority(&root, &connection(&daemon, 2));
        client
            .command(
                "orchestration.run.create",
                completed_run(2, FOREIGN, definition()).as_object(),
                Some(FOREIGN),
                None,
            )
            .unwrap();
    }
    let daemon = serve_native_authority_for_owner(&root, 1, false);
    let connection = connection(&daemon, 1);
    let client = swarm_dispatch::connect_authority(&root, &connection);
    verify(root, connection, |payload, id| {
        client
            .command(
                "orchestration.run.create",
                payload.as_object(),
                Some(id),
                None,
            )
            .unwrap()
    });
}

fn definition() -> Value {
    json!({"schema":"tofu.orchestration/v1","name":"Historical layout fixture",
        "nodes":[{"id":"start","type":"control","kind":"start","pos":{"x":555,"y":-81}},
                 {"id":"stop","type":"control","kind":"stop"}],
        "edges":[{"from":"start","to":"stop"}]})
}

fn completed_run(owner: u64, id: &str, definition: Value) -> Value {
    json!({"run_id":id,"user_id":owner,"tenant_id":"","name":id,"orch_id":"historical-layout-fixture",
    "completed_control_flow":{"definition":definition,"final":"historical result","events":[
        {"type":"execution_journal_start"}, {"type":"execution_journal_ready"},
        {"type":"flow_start"}, {"type":"flow_complete","lifecycle_status":"done","ok":true},
    ]}})
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(Value, &str) -> Value) {
    let old = definition();
    let mut explicit = old.clone();
    explicit["nodes"][1]["pos"] = json!({"x":-73.5,"y":19});
    seed(completed_run(1, LEGACY, old.clone()), LEGACY);
    seed(completed_run(1, AUTHORED, explicit.clone()), AUTHORED);
    let client = swarm_dispatch::connect_authority(&root, &connection);
    let persisted = |id| {
        client
            .query(
                "orchestration.run.get",
                json!({
                    "run_id":id,"user_id":1,"tenant_id":"",
                })
                .as_object(),
                None,
                None,
            )
            .unwrap()["definition"]
            .clone()
    };
    assert_eq!(persisted(LEGACY), old);
    assert_eq!(persisted(AUTHORED), explicit);

    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_PROCESS_ROLE", "api");
    });
    let get_run = |suffix: &str| get(server.address, &format!("{TASKS}{suffix}"));
    let authored = json_response(&get_run(&format!("/{AUTHORED}")), 200);
    assert_eq!(authored["data"]["run"]["definition"], explicit);
    let foreign = get_run(&format!("/{FOREIGN}"));
    json_response(&foreign, 404);
    assert!(!foreign.contains("historical result"));
    let foreign = get_run(&format!("/{FOREIGN}/events?cursor=2"));
    assert_eq!(json_response(&foreign, 404)["events"], json!([]));

    let first_list = json_response(&get_run("?limit=1"), 200);
    assert_eq!(
        first_list["data"]["page"],
        json!({"limit":1,"has_more":true,"next_limit":51})
    );
    let full_list = json_response(&get_run("?limit=2"), 200);
    assert_eq!(
        full_list["data"]["page"],
        json!({"limit":2,"has_more":false,"next_limit":null})
    );
    let runs = full_list["data"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(first_list["data"]["runs"], json!([runs[0]]));
    for id in [LEGACY, AUTHORED] {
        let row = runs.iter().find(|row| row["id"] == id).unwrap();
        assert!(row.get("definition").is_none());
    }

    let detail = get_run(&format!("/{LEGACY}"));
    let replay = get_run(&format!("/{LEGACY}/events"));
    let statuses = [&detail, &replay].map(|response| response.lines().next().unwrap_or(""));
    assert!(
        statuses
            .iter()
            .all(|line| line.starts_with("HTTP/1.1 200 ")),
        "{statuses:?}"
    );
    let detail = json_response(&detail, 200);
    let projected = &detail["data"]["run"]["definition"];
    assert_eq!(projected["nodes"][0]["pos"], json!({"x":40,"y":30}));
    assert_eq!(projected["nodes"][1]["pos"], json!({"x":40,"y":180}));
    assert_eq!(projected["edges"], old["edges"]);
    assert_eq!(detail["data"]["run"]["outcome"]["category"], "success");

    let replay = json_response(&replay, 200);
    let events = replay["data"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["type"], "execution_journal_start");
    assert_eq!(events[3]["type"], "flow_complete");
    assert_eq!(replay["data"]["done"], true);
    assert_eq!(replay["data"]["run"]["definition"], *projected);
    let next = replay["data"]["next_cursor"].as_i64().unwrap();
    let suffix = json_response(&get_run(&format!("/{LEGACY}/events?cursor=2")), 200);
    assert_eq!(suffix["data"]["events"], json!(events[1..]));
    assert_eq!(
        suffix["data"]["cursor"],
        json!({"requested":2,"next":next,"reset":false})
    );
    let reset = json_response(
        &get_run(&format!("/{LEGACY}/events?cursor={}", next + 1)),
        200,
    );
    assert_eq!(reset["data"]["events"], json!([]));
    assert_eq!(
        reset["data"]["cursor"],
        json!({"requested":next + 1,"next":next,"reset":true})
    );
    assert_eq!(persisted(LEGACY), old);
    assert_eq!(persisted(AUTHORED), explicit);
}
