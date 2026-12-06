//! Read migrated simulation rows through the production HTTP and storage entry points.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use tofu_contracts::trading_sim_read::{Archive, INDEX_ONLY};
use tofu_storage_client::contract::{
    trading_list_limit, trading_owner_prefix, trading_row_key, trading_storage_manifest,
    TRADING_BATCH, TRADING_GET, TRADING_LIST,
};
use tofu_storage_client::StorageV2Client;

#[test]
fn sqlite_serves_owned_simulation_archive() {
    execute(false);
}

#[test]
#[ignore = "requires a source-matched standalone TOFUDB_CERTIFICATION_BIN"]
fn tofudb_serves_owned_simulation_archive() {
    execute(true);
}

fn execute(native_storage: bool) {
    let root = scratch("native-trading-archive");
    let sidecar = (!native_storage).then(|| Sidecar::start(&root));
    let authority = native_storage.then(|| start_native_authority(&root, false));
    let port = match &sidecar {
        Some(sidecar) => sidecar.authority.port,
        None => authority.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    if native_storage {
        connection["tenantId"] = json!(1);
    } else {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    }
    let store = connect_authority(&root, &connection);
    let api = launch_server(&root, &connection, true);
    let read = |path: &str, status| json_response(&get(api.address, path), status);
    let sessions = "/api/v4/trading/sim/sessions";
    let detail = "/api/v4/trading/sim/session/legacy%2B123";
    let journal = "/api/v4/trading/sim/journal/legacy%2B123";
    assert_eq!(read(sessions, 200)["data"]["sessions"], json!([]));
    assert_eq!(read(detail, 404)["code"], "trading_sim_session_not_found");
    assert_eq!(read(journal, 200)["data"]["journal"], json!([]));

    store
        .command(
            "plugin.register",
            json!({"manifest":trading_storage_manifest()}).as_object(),
            Some("trading-archive-fixture-manifest"),
            None,
        )
        .unwrap();
    let owner = store.owner_id();
    let sessions_table = Archive::Sessions.table();
    let journal_table = Archive::Journal.table();
    let archived_result = json!({
        "metrics":{"total_fees":0.125},
        "benchmark":{"name":"legacy-index"},
        "full_equity_trace": "daily result body ".repeat(256),
        "total_fees": 99,
    });
    let mut rows = vec![mutation(
        owner,
        sessions_table,
        json!({
            "id":1,"session_id":"legacy+123","created_at":"2024-01-09 01:00:00",
            "status":"completed","start_date":"2024-01-05","end_date":"2024-01-08","initial_capital":1000.0,
            "total_trades":3,"winning_trades":1,"total_pnl":-2.5,
            "config_json":"{\"risk_level\":\"conservative\"}","result_json":archived_result.to_string(),
        }),
    )];
    // A second storage page must be scanned even when the caller asks for one entry.
    for id in 2..=(trading_list_limit() as u64 + 1) {
        rows.push(mutation(owner, sessions_table, json!({
            "id":id,"session_id":format!("older-{id}"),"created_at":"2024-01-01 00:00:00",
            "status":"error","start_date":"2024-01-01","end_date":"2024-01-02","initial_capital":1000.0,
            "config_json":"malformed legacy config","result_json":"null",
        })));
    }
    let newest_id = 9_007_199_254_740_995_u64;
    for (id, session, date, entry_type, signals) in [
        (
            6,
            "legacy+123",
            "2024-01-05",
            "step_summary",
            json!({"actions":[{"symbol":"FUND"}]}).to_string(),
        ),
        (
            7,
            "legacy+123",
            "2024-01-08",
            "step_summary",
            "truncated legacy text".into(),
        ),
        (newest_id, "legacy+123", "2024-01-08", "sell", "{}".into()),
        (8, "another-session", "2024-01-08", "sell", "{}".into()),
        (9, "", "2024-01-08", "sell", "{}".into()),
    ] {
        rows.push(mutation(
            owner,
            journal_table,
            json!({
                "id":id,"session_id":session,"sim_date":date,"entry_type":entry_type,
                "amount":5.0,"reasoning":"retained justification","signals_json":signals,
            }),
        ));
    }
    for (index, batch) in rows.chunks(trading_list_limit()).enumerate() {
        store
            .command(
                TRADING_BATCH,
                json!({"mutations":batch}).as_object(),
                Some(&format!("trading-archive-fixture-seed-{index}")),
                None,
            )
            .unwrap();
    }

    let listing = read("/api/v4/trading/sim/sessions?limit=1", 200);
    let latest = &listing["data"]["sessions"][0];
    assert_eq!(latest["session"]["session_id"], "legacy+123");
    assert_eq!(latest["strategy"], "conservative");
    assert_eq!(latest["metrics"]["total_fees"], 0.125);
    assert!(latest.get("result_json").is_none());
    let stats = read(detail, 200);
    assert_eq!(stats["data"]["total_pnl"], -2.5);
    assert_eq!(stats["data"]["trade_count"], 3);
    assert_eq!(stats["data"]["winning_trades"], 1);
    assert_eq!(stats["data"]["total_fees"], 0.125);
    assert_eq!(stats["data"]["benchmark"]["name"], "legacy-index");
    let older = read("/api/v4/trading/sim/session/older-2", 200);
    assert_eq!(older["data"]["metrics"], json!({}));
    let latest = read(&format!("{journal}?limit=1"), 200);
    assert_eq!(latest["data"]["journal"][0]["id"], newest_id.to_string());
    let filtered = read(&format!("{journal}?type=step_summary"), 200);
    let filtered = filtered["data"]["journal"].as_array().unwrap();
    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0]["id"], "6");
    assert_eq!(filtered[0]["signals"]["actions"][0]["symbol_name"], "FUND");
    assert_eq!(filtered[1]["id"], "7");
    assert_eq!(filtered[1]["signals"], json!({}));
    assert_eq!(
        read(&format!("{journal}?limit=0"), 200)["data"]["journal"],
        json!([])
    );
    assert_eq!(
        read(&format!("{journal}?limit=1&limit=2"), 400)["code"],
        "bad_request"
    );
    assert_projection(&store, sessions_table);
    assert_strategy_archive(&store, api.address);
}

fn mutation(owner: u64, table: &str, row: Value) -> Value {
    let key = trading_row_key(owner, table, &[row["id"].clone()]).unwrap();
    json!({
        "action":"put",
        "expected_version":0,
        "document":{
            "key":key,"logical_table":table,"owner_user_id":owner,
            "row":row,"source":"legacy-sidecar-import","schema_version":1,
        }
    })
}

fn assert_projection(store: &StorageV2Client, table: &str) {
    let owner = store.owner_id();
    let key = trading_row_key(owner, table, &[json!(1)]).unwrap();
    let full = store
        .query(TRADING_GET, json!({"key":key}).as_object(), None, None)
        .unwrap();
    let filter = json!({
        (INDEX_ONLY):true,"limit":trading_list_limit(),
        "filters":{"logical_table":table,"owner_user_id":owner},
        "key_prefix": trading_owner_prefix(owner, table).unwrap(),
    });
    let listed = store
        .query(TRADING_LIST, filter.as_object(), None, None)
        .unwrap();
    let header = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["document"]["key"] == full["document"]["key"])
        .expect("first session appears in the retained archive scan");
    assert_eq!(header["version"], full["version"]);
    assert_eq!(header["document"]["owner_user_id"], owner);
    assert!(
        full["document"]["row"]["result_json"]
            .as_str()
            .unwrap()
            .len()
            > 4096
    );
    assert_eq!(header["document"]["row"].as_object().unwrap().len(), 3);
    assert!(!header["document"]["row"]
        .as_object()
        .unwrap()
        .contains_key("result_json"));
}

fn assert_strategy_archive(store: &StorageV2Client, address: SocketAddr) {
    let owner = store.owner_id();
    let strategies = Archive::Strategies.table();
    let performance = Archive::Performance.table();
    let mut rows = vec![
        mutation(
            owner,
            strategies,
            json!({"id":31,"name":"Allocation","type":"allocation","status":"active"}),
        ),
        mutation(
            owner,
            strategies,
            json!({"id":32,"name":"Exit","type":"sell_signal","status":"inactive"}),
        ),
        mutation(
            owner,
            strategies,
            json!({"id":33,"name":"Entry","type":"buy_signal","status":"active"}),
        ),
    ];
    for (id, strategy, value) in [
        (1, 31, Some(-10.0)),
        (2, 31, Some(5.0)),
        (3, 31, Some(0.0)),
        (4, 31, Some(10.0)),
        (5, 31, None),
        (6, 31, Some(15.0)),
        (7, 32, None),
        (8, 99, Some(1000.0)),
    ] {
        rows.push(mutation(
            owner,
            performance,
            json!({
                "id": id, "strategy_id": strategy, "return_pct": value,
                "source":"simulation","created_at":format!("2024-01-{id:02} 01:00:00"),
                "detail_json":"retained research data ".repeat(256),
            }),
        ));
    }
    store
        .command(
            TRADING_BATCH,
            json!({"mutations":rows}).as_object(),
            Some("trading-archive-strategy-seed"),
            None,
        )
        .unwrap();

    let response = json_response(&get(address, "/api/v4/trading/sim/strategies"), 200);
    let data = &response["data"];
    assert_eq!(
        data["aggregate"],
        json!({
            "total_strategies":3,"active_count":2,"with_performance_data":1,"avg_win_rate":60.0
        })
    );
    assert_eq!(
        data["strategies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["31", "33", "32"],
    );
    let results = data["performance"].as_object().unwrap();
    assert_eq!(
        results.keys().map(String::as_str).collect::<Vec<_>>(),
        ["31", "32"]
    );
    let allocation = &results["31"];
    assert_eq!(allocation["win_rate"], 60.0);
    assert_eq!(allocation["avg_return"], 4.0);
    assert_eq!(allocation["best_return"], 15.0);
    assert_eq!(allocation["worst_return"], -10.0);
    assert_eq!(allocation["total_uses"], 5);
    let recent = allocation["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 5);
    assert_eq!(recent[0]["date"], "2024-01-06 01:00:00");
    assert_eq!(recent[1]["return_pct"], Value::Null);
    assert_eq!(recent[4]["date"], "2024-01-02 01:00:00");
    assert_eq!(results["32"]["total_uses"], 0);
    assert_eq!(results["32"]["win_rate"], Value::Null);
    assert_eq!(results["32"]["avg_return"], Value::Null);

    let filter = json!({
        (INDEX_ONLY):true,
        "filters":{"logical_table":performance,"owner_user_id":owner},
        "key_prefix":trading_owner_prefix(owner, performance).unwrap(),
    });
    let listed = store
        .query(TRADING_LIST, filter.as_object(), None, None)
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 8);
    for header in listed.as_array().unwrap() {
        assert!(header["document"]["row"].get("detail_json").is_none());
    }
}
