//! Bulk clear survives lost replies and preserves the versions the owner approved.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use sha2::{Digest, Sha256};
use tofu_storage_client::contract::{
    trading_row_key, trading_storage_manifest, TRADING_BATCH, TRADING_GET, TRADING_PUT,
};

const ROUTE: &str = "/api/v4/trading/holdings/all";
const BOOK: &str = "/api/v4/trading/holdings";

#[test]
fn sqlite_recovers_bulk_clear_when_an_accepted_sale_reply_is_lost() {
    execute(false);
}

#[test]
#[ignore = "requires a source-matched standalone TOFUDB_CERTIFICATION_BIN"]
fn tofudb_retains_an_exact_bulk_clear_result() {
    execute(true);
}

fn execute(native: bool) {
    let root = scratch("native-trading-bulk-clear");
    let sidecar = (!native).then(|| Sidecar::start_losing_command_reply(&root, TRADING_BATCH));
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
    assert_eq!(
        json_response(&remove(api.address, "unused", None), 404)["code"],
        "trading_holding_clear_not_found"
    );

    store
        .command(
            "plugin.register",
            json!({"manifest":trading_storage_manifest()}).as_object(),
            Some("holding-clear-fixture-manifest"),
            None,
        )
        .unwrap();
    let owner = store.owner_id();
    let table = "trading_holdings";
    let seed = |id: i64, version: u64, amount: f64| {
        let key = trading_row_key(owner, table, &[json!(id)]).unwrap();
        store.command(
            TRADING_PUT,
            json!({"document":{
                "key":key,"owner_user_id":owner,"logical_table":table,"schema_version":1,"source":"fixture",
                "row":{"id":id,"user_id":owner,"symbol":format!("FUND-{id}"),"asset_name":"book",
                    "shares":3.0,"buy_price":amount,"buy_date":"2024-01-08","note":"","updated_at":100,"created_at":100},
            },"expected_version":version}).as_object(),
            Some(&format!("holding-clear-fixture-seed-{id}-{version}")),
            None,
        ).unwrap()
    };
    seed(7, 0, 2.5);
    seed(8, 0, 1.7);
    seed(9, 0, 4.2);
    // The owner approved version 1. Another writer changes it before clear.
    seed(8, 1, 1.9);
    let proposal = json!({"holdings":[
        {"holding_id":"10","expected_version":"1"},
        {"holding_id":"7","expected_version":"1"},
        {"holding_id":"8","expected_version":"1"},
    ]});
    let accepted = json_response(&remove(api.address, "confirmed", Some(&proposal)), 200);
    assert_eq!(
        accepted["data"],
        json!({"deleted":1,"conflicts":[
            {"holding_id":"8","reason":"version_changed"},
            {"holding_id":"10","reason":"missing"},
        ]})
    );
    let resume = json_response(&remove(api.address, "confirmed", None), 200);
    assert_eq!(resume["data"], accepted["data"]);
    let material = format!("trading.holding.clear\0{owner}\0portfolio\0confirmed");
    let command = format!("http:{:x}", Sha256::digest(material));
    let key = trading_row_key(owner, "trading_holding_clear_receipts", &[json!(command)]).unwrap();
    let retained = store
        .query(TRADING_GET, json!({"key":key}).as_object(), None, None)
        .unwrap();
    assert_eq!(retained["document"]["row"].to_string().len(), 285);

    let changed = json!({"holdings":[{"holding_id":"9","expected_version":"1"}]});
    assert_eq!(
        json_response(&remove(api.address, "confirmed", Some(&changed)), 409)["code"],
        "trading_holding_selection_changed"
    );

    let portfolio = json_response(&get(api.address, BOOK), 200);
    let mut ids: Vec<_> = portfolio["data"]["holdings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["id"].as_str().unwrap(),
                row["version"].as_str().unwrap(),
            )
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [("8", "2"), ("9", "1")]);
    let journal = json_response(&get(api.address, "/api/v4/trading/transactions"), 200);
    let entries = journal["data"]["transactions"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["symbol"], "FUND-7");
    assert_eq!(entries[0]["type"], "sell");
    assert_eq!(entries[0]["amount"], 7.5);
}

fn remove(address: SocketAddr, key: &str, selection: Option<&Value>) -> String {
    let body = selection.map(ToString::to_string).unwrap_or_default();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    write!(
        stream,
        "DELETE {ROUTE} HTTP/1.1\r\nHost: test\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}
