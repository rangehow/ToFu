//! Public standing instructions and portfolio projections over actual SQLite records.
use super::knowledge_batch_upload::json_response;
use super::*;

const INSTRUCTION: &str = "router.instruction.v1";
const APPLICATION: &str = "router.instruction.application.v1";
const PORTFOLIO: &str = "router.portfolio.opportunity.v1";

#[test]
fn sqlite_router_reads_filter_exact_partitions() {
    let root = scratch("sqlite-router-reads");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    for (namespace, key, owner, id, state) in [
        (
            INSTRUCTION,
            "1:instruction-live",
            1,
            "instruction-live",
            "active",
        ),
        (
            INSTRUCTION,
            "1:instruction-cancelled",
            1,
            "instruction-cancelled",
            "cancelled",
        ),
        (
            INSTRUCTION,
            "2:instruction-foreign",
            2,
            "instruction-foreign",
            "active",
        ),
        (
            APPLICATION,
            "1:instruction-live:application-visible",
            1,
            "application-visible",
            "applied",
        ),
        (
            APPLICATION,
            "1:instruction-cancelled:application-other",
            1,
            "application-other",
            "applied",
        ),
        (
            APPLICATION,
            "2:instruction-live:application-foreign",
            2,
            "application-foreign",
            "applied",
        ),
        (
            PORTFOLIO,
            "1:portfolio-visible",
            1,
            "portfolio-visible",
            "proposed",
        ),
        (
            PORTFOLIO,
            "2:portfolio-foreign",
            2,
            "portfolio-foreign",
            "proposed",
        ),
    ] {
        sidecar.seed(
            "record.put",
            json!({
                "namespace":namespace,"key":key,"expected_version":0,
                "value":{"owner":owner,"id":id,"state":state}
            }),
            id,
        );
    }
    let connection = root.join("storage-connection.json");
    let server = start_server_at_connection(
        root,
        json!({
            "host":"127.0.0.1", "port":sidecar.authority.port, "token":TOKEN,
            "backend":"sqlite", "protocol":"storage.v1", "ownerId":1,
        }),
        |_, _| {},
    );
    let fetch = |suffix: &str, status| {
        let body = json_response(
            &get(server.address, &format!("/api/v4/router/{suffix}")),
            status,
        );
        if status == 200 {
            body["data"].clone()
        } else {
            body
        }
    };
    let list = fetch("instructions", 200);
    assert_eq!(list["instructions"].as_array().unwrap().len(), 1);
    assert_eq!(list["instructions"][0]["id"], "instruction-live");
    let cancelled = fetch("instructions?includeCancelled=true", 200);
    assert_eq!(cancelled["instructions"].as_array().unwrap().len(), 2);
    let detail = fetch("instructions?instructionId=instruction-live", 200);
    assert_eq!(detail["instruction"], list["instructions"][0]);
    assert_eq!(detail["applications"].as_array().unwrap().len(), 1);
    assert_eq!(detail["applications"][0]["id"], "application-visible");
    assert_eq!(
        fetch(
            "instructions?instructionId=instruction-live&cursor=application-visible",
            200
        )["applications"],
        json!([])
    );
    fetch("instructions?instructionId=instruction-foreign", 400);
    assert_eq!(fetch("portfolio", 200)["counts"]["proposed"], 1);

    let storage = tofu_front_host::storage_auth::open_storage_client(&connection, 1).unwrap();
    for (operation, payload) in [
        (
            "record.get",
            json!({"namespace":INSTRUCTION, "key":"2:instruction-foreign"}),
        ),
        ("record.list", json!({"namespace":PORTFOLIO, "prefix":"2:"})),
        (
            "record.list",
            json!({"namespace":APPLICATION, "prefix":"1:"}),
        ),
        (
            "record.list",
            json!({"namespace":APPLICATION, "prefix":"1:instruction-live:", "after_key":"1:instruction-cancelled:application-other"}),
        ),
        (
            "record.list",
            json!({"namespace":PORTFOLIO, "prefix":"1:", "tenant_id":"wrong"}),
        ),
    ] {
        let error = storage
            .query(operation, payload.as_object(), None, None)
            .unwrap_err();
        assert_eq!(error.code, "database_forbidden", "{operation} {payload}");
    }
}
