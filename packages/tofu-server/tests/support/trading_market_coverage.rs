//! Archived coverage composes through public HTTP and both native authorities.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use tofu_contracts::trading_market_coverage as coverage;
use tofu_storage_client::contract::{
    trading_coverage_key, trading_market_archive, trading_storage_manifest, TRADING_LIST,
    TRADING_PUT,
};

const QUERY: &str =
    "/api/v4/trading/sim/coverage?symbols=FUND,EMPTY&start_date=2024-01-30&end_date=2024-02-03";

#[test]
fn sqlite_api_counts_retained_simulation_sources() {
    execute(false);
}

#[test]
#[ignore = "requires a source-matched standalone TOFUDB_CERTIFICATION_BIN"]
fn tofudb_api_counts_retained_simulation_sources() {
    execute(true);
}

fn execute(native: bool) {
    let root = scratch("native-trading-market-coverage");
    let sidecar = (!native).then(|| Sidecar::start(&root));
    let authority = native.then(|| start_native_authority(&root, false));
    let port = match &sidecar {
        Some(sidecar) => sidecar.authority.port,
        None => authority.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if native {
        connection["tenantId"] = json!(1);
    } else {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    }
    let store = connect_authority(&root, &connection);
    let api = launch_server(&root, &connection, true);
    let empty = json_response(&get(api.address, QUERY), 200);
    assert_eq!(
        empty["data"]["prices"]["FUND"],
        json!({"count":0,"first":null,"last":null})
    );
    assert_eq!(empty["data"]["intel"]["total_days"], 5);
    assert_eq!(empty["data"]["intel"]["avg_items_per_day"], 0.0);

    store
        .command(
            "plugin.register",
            json!({"manifest":trading_storage_manifest()}).as_object(),
            Some("market-coverage-fixture-manifest"),
            None,
        )
        .unwrap();
    let market = trading_market_archive();
    let mut cells = vec![
        row(
            market.table,
            market.legacy_id_key(7).unwrap(),
            json!({
                "id":7, "symbol":"FUND", "date":"2024-01-30","nav":1.04,"open":0,
            }),
        ),
        row(
            market.table,
            market.row_key("FUND", "2024-02-03").unwrap(),
            json!({
                "symbol":"FUND","date":"2024-02-03","nav":1.1,"open":1.06,
            }),
        ),
    ];
    for (name, data) in [
        (
            "indices",
            json!({"id":1,"secid":"1.000300","date":"2024-01-30"}),
        ),
        (
            "indices",
            json!({"id":2,"secid":"1.000300","date":"2024-02-04"}),
        ),
        ("macro", json!({"id":2,"indicator":"ppi","date":"2024-02"})),
        (
            "intel",
            json!({"id":3,"published_date":"2024-02-01","raw_content":"private article text","source_url":"https://example.invalid/retained"}),
        ),
        ("intel", json!({"id":4,"published_date":"2024-02-01"})),
        ("intel", json!({"id":5,"published_date":"2024-01-30"})),
        ("intel", json!({"id":6,"published_date":""})),
    ] {
        let dataset = coverage::dataset(name).unwrap();
        let key = trading_coverage_key(dataset, data["id"].as_i64().unwrap()).unwrap();
        cells.push(row(&dataset.table, key, data));
    }
    for cell in &cells {
        if let Some(sidecar) = &sidecar {
            sidecar.seed_shared_market_observation(cell);
        } else {
            let key = cell["document"]["key"].as_str().unwrap();
            store
                .command(TRADING_PUT, cell.as_object(), Some(key), None)
                .unwrap();
        }
    }

    let response = json_response(&get(api.address, QUERY), 200);
    let report = &response["data"];
    assert_eq!(report["source"], "retained_archive");
    assert_eq!(
        report["prices"]["FUND"],
        json!({"count":2,"first":"2024-01-30","last":"2024-02-03"})
    );
    assert_eq!(
        report["prices"]["EMPTY"],
        json!({"count":0,"first":null,"last":null})
    );
    assert_eq!(report["indices"]["沪深300"]["count"], 1);
    assert_eq!(report["indices"]["上证指数"]["count"], 0);
    assert_eq!(report["macro"]["ppi"]["count"], 1);
    assert_eq!(
        report["intel"],
        json!({
            "total_items":3,"dates_covered":2,"total_days":5,"coverage_pct":40.0,"avg_items_per_day":1.5,
        })
    );
    let bad = "/api/v4/trading/sim/coverage?symbols=FUND&start_date=2024-02-30&end_date=2024-02-03";
    assert_eq!(
        json_response(&get(api.address, bad), 400)["code"],
        "bad_request"
    );

    let intel = coverage::dataset("intel").unwrap();
    let mut query = json!({
        (coverage::projection()):true, "key_prefix":intel.prefix(),
        "filters":{"logical_table":intel.table,"owner_user_id":coverage::owner()}
    });
    let page = store
        .query(TRADING_LIST, query.as_object(), None, None)
        .unwrap();
    assert_eq!(page.as_array().unwrap().len(), 4);
    for receipt in page.as_array().unwrap() {
        let row = receipt["document"]["row"].as_object().unwrap();
        assert_eq!(row.len(), 2);
        assert!(row.contains_key("published_date"));
        assert!(row.contains_key("id"));
    }
    query["key_prefix"] = json!("row|trading_sim_prices|00000000000000000000|");
    assert!(store
        .query(TRADING_LIST, query.as_object(), None, None)
        .is_err());
}

fn row(table: &str, key: String, data: Value) -> Value {
    json!({
        "expected_version":0,
        "document":{
            "key":key,"logical_table":table,"owner_user_id":coverage::owner(),
            "row":data,"source":"legacy-sidecar-import","schema_version":1,
        }
    })
}
