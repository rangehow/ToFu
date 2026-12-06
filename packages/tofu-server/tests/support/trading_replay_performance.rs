//! Owner-scoped performance over settlement receipts in both Rust authorities.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use tofu_contracts::trading_market_coverage as coverage;
use tofu_contracts::trading_replay_read::{
    PERFORMANCE_HEADER, PERFORMANCE_STEPS, RUN_TABLE, STEP_TABLE,
};
use tofu_storage_client::contract::{
    trading_coverage_key, trading_replay_step_prefix, trading_row_key, trading_storage_manifest,
    TRADING_BATCH, TRADING_GET, TRADING_LIST, TRADING_PUT,
};

const RUN: &str = "00000000-0000-0000-0000-000000000701";
const OTHER_RUN: &str = "00000000-0000-0000-0000-000000000702";
const EMPTY_RUN: &str = "00000000-0000-0000-0000-000000000703";
const REQUEST: &str = "00000000-0000-0000-0000-000000000704";

#[test]
fn sqlite_api_reports_terminal_trading_performance() {
    execute(false);
}

#[test]
#[ignore = "requires a source-matched standalone TOFUDB_CERTIFICATION_BIN"]
fn tofudb_api_reports_terminal_trading_performance() {
    execute(true);
}

fn execute(native: bool) {
    let root = scratch("native-replay-performance");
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
    let read = |run: &str, status| {
        json_response(
            &get(
                api.address,
                &format!("/api/v4/trading/replays/{run}/performance"),
            ),
            status,
        )
    };

    let benchmark = |run: &str, query: &str, status| {
        json_response(
            &get(
                api.address,
                &format!("/api/v4/trading/replays/{run}/benchmark{query}"),
            ),
            status,
        )
    };
    assert_eq!(benchmark(RUN, "", 404)["code"], "not_found");
    assert_eq!(read(RUN, 404)["code"], "not_found");
    store
        .command(
            "plugin.register",
            json!({"manifest":trading_storage_manifest()}).as_object(),
            Some("performance-manifest"),
            None,
        )
        .unwrap();
    let owner = store.owner_id();
    let make_header = |run, status, version, date: Option<&str>| {
        let checkpoint = date.map(|date| {
            json!({
                "version": 1, "settled_through": date, "holdings": {"private": "not reported"},
            })
            .to_string()
        });
        write(
            owner,
            RUN_TABLE,
            &[run],
            version,
            json!({
                "run_id": run, "state": {"status": status, "checkpoint": checkpoint},
            }),
        )
    };
    let make_step = |run, date, status, equity, fees, closed| {
        let receipt = json!({
            "date": date, "request_id": REQUEST, "status": status,
            "report": {
                "date": date, "cash": 80, "equity": equity,
                "total_fees": fees, "closed_trades": closed, "winning_trades": closed,
                "decisions": [{"reason": "retained private decision text"}],
            },
        })
        .to_string();
        write(
            owner,
            STEP_TABLE,
            &[run, date],
            0,
            json!({
                "run_id": run, "date": date, "receipt": receipt,
            }),
        )
    };
    let put = |id: &str, mutation: Value| {
        store
            .command(TRADING_PUT, mutation.as_object(), Some(id), None)
            .unwrap()
    };
    put("start", make_header(RUN, "running", 0, None));
    assert_eq!(read(RUN, 409)["code"], "trading_replay_report_pending");
    assert_eq!(
        benchmark(RUN, "", 409)["code"],
        "trading_replay_report_pending"
    );
    for query in [
        "?index=unknown",
        "?index=1.000300&index=1.000300",
        "?other=1",
    ] {
        assert_eq!(benchmark(RUN, query, 400)["code"], "bad_request");
    }
    put("empty", make_header(EMPTY_RUN, "running", 0, None));
    put("empty-cancel", make_header(EMPTY_RUN, "cancelled", 1, None));
    let empty_key = trading_row_key(owner, RUN_TABLE, &[json!(EMPTY_RUN)]).unwrap();
    let projected = store
        .query(
            TRADING_GET,
            json!({"key":empty_key, (PERFORMANCE_HEADER):true}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(projected["version"], 2, "{projected}");
    assert_eq!(
        projected["document"]["row"].get("settled_through"),
        Some(&Value::Null),
        "{projected}"
    );
    let empty_list = store
        .query(
            TRADING_LIST,
            json!({
                (PERFORMANCE_STEPS): EMPTY_RUN,
                "filters":{"logical_table":STEP_TABLE, "owner_user_id":owner},
                "key_prefix": trading_replay_step_prefix(owner, EMPTY_RUN).unwrap(),
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(empty_list, json!([]), "{empty_list}");
    let empty = read(EMPTY_RUN, 200);
    assert_eq!(empty["data"]["equity_curve"], json!([]));
    for field in [
        "first_equity",
        "final_equity",
        "total_return_pct",
        "drawdown",
    ] {
        assert_eq!(empty["data"].get(field), Some(&Value::Null));
    }
    put(
        "unrelated-step",
        make_step(OTHER_RUN, "2024-01-03", "running", 1.0, 0, 0),
    );

    let dates = ["2024-01-02", "2024-01-09", "2024-01-31", "2024-02-01"];
    for (index, (date, equity)) in dates
        .into_iter()
        .zip([100.0, 120.0, 90.0, 108.0])
        .enumerate()
    {
        let status = if index == 3 { "complete" } else { "running" };
        let header = make_header(RUN, status, index + 1, Some(date));
        let step = make_step(RUN, date, status, equity, index, usize::from(index == 3));
        store
            .command(
                TRADING_BATCH,
                json!({"mutations":[header,step]}).as_object(),
                Some(&format!("step-{date}")),
                None,
            )
            .unwrap();
    }
    let dataset = coverage::dataset("indices").unwrap();
    for row in [
        json!({"id":1,"secid":"1.000300","date":dates[0],"close":"old bad close"}),
        json!({"id":2,"secid":"1.000300","date":dates[0],"close":300,"raw":"private market payload"}),
        json!({"id":3,"secid":"1.000300","date":dates[3],"close":330}),
        json!({"id":4,"secid":"1.000300","date":"2024-01-03","close":"unobserved bad close"}),
        json!({"id":5,"secid":"1.000001","date":dates[1],"close":200}),
    ] {
        let key = trading_coverage_key(dataset, row["id"].as_i64().unwrap()).unwrap();
        let cell = json!({
            "expected_version":0,
            "document":{
                "key":key,"logical_table":dataset.table,"owner_user_id":coverage::owner(),
                "row":row,"source":"legacy-sidecar-import","schema_version":1,
            },
        });
        if let Some(sidecar) = &sidecar {
            sidecar.seed_shared_market_observation(&cell);
        } else {
            put(&key, cell);
        }
    }
    let compared = benchmark(RUN, "", 200);
    assert!(!compared.to_string().contains("private market payload"));
    let report = &compared["data"];
    assert_eq!(report["index_id"], "1.000300");
    assert_eq!(
        report["curve"],
        json!([
            {"date":dates[0],"equity":100.0,"index_close":300.0,"index_equity":100.0},
            {"date":dates[3],"equity":108.0,"index_close":330.0,"index_equity":report["curve"][1]["index_equity"]},
        ])
    );
    assert!((report["curve"][1]["index_equity"].as_f64().unwrap() - 110.0).abs() < 1e-10);
    assert_eq!(report["benchmark_return_pct"], 10.0);
    assert_eq!(report["replay_return_pct"], 8.0);
    assert_eq!(report["alpha_pct"], -2.0);
    let sparse = benchmark(RUN, "?index=1.000001", 200);
    assert_eq!(sparse["data"]["curve"].as_array().unwrap().len(), 1);
    assert_eq!(sparse["data"]["benchmark_return_pct"], Value::Null);
    assert_eq!(sparse["data"]["alpha_pct"], Value::Null);
    assert_eq!(benchmark(EMPTY_RUN, "", 200)["data"]["curve"], json!([]));

    let complete = read(RUN, 200);
    let report = &complete["data"];
    assert_eq!(report["total_return_pct"], 8.0);
    assert_eq!(report["first_equity"], 100.0);
    assert_eq!(report["final_equity"], 108.0);
    assert_eq!(report["total_fees"], 3.0);
    assert_eq!(report["closed_trades"], 1);
    assert_eq!(report["winning_trades"], 1);
    assert_eq!(report["risk"]["win_rate_pct"], 100.0);
    assert_eq!(report["risk"]["profit_factor"], 1.6);
    assert!(
        report["risk"]["annualized_volatility_pct"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert_eq!(
        report["drawdown"],
        json!({
            "percent": 25.0, "peak_date": dates[1], "trough_date": dates[2], "periods_to_trough": 1,
        })
    );
    assert_eq!(
        report["equity_curve"]
            .as_array()
            .unwrap()
            .iter()
            .map(|day| day["date"].as_str().unwrap())
            .collect::<Vec<_>>(),
        dates
    );
    assert!(!complete
        .to_string()
        .contains("retained private decision text"));

    let mut query = json!({
        (PERFORMANCE_STEPS): RUN, "limit": 2,
        "filters": {"logical_table": STEP_TABLE, "owner_user_id": owner},
        "key_prefix": trading_replay_step_prefix(owner, RUN).unwrap(),
    });
    let list = |query: &Value| {
        store
            .query(TRADING_LIST, query.as_object(), None, None)
            .unwrap()
    };
    let first = list(&query);
    let page = first.as_array().unwrap();
    assert_eq!(page.len(), 2);
    assert!(!first.to_string().contains("decisions"));
    query["after_key"] = page[1]["document"]["key"].clone();
    let second = list(&query);
    assert_eq!(second.as_array().unwrap().len(), 2);
    assert!(second
        .as_array()
        .unwrap()
        .iter()
        .all(|step| { !page.contains(step) && step["document"]["row"]["run_id"] == RUN }));

    put(
        "corrupt-run",
        make_header(RUN, "complete", 5, Some(dates[3])),
    );
    assert_eq!(read(RUN, 502)["code"], "trading_replay_integrity");
    assert_eq!(benchmark(RUN, "", 502)["code"], "trading_replay_integrity");
}

fn write(owner: u64, table: &str, parts: &[&str], version: usize, row: Value) -> Value {
    let values: Vec<_> = parts.iter().map(|part| json!(part)).collect();
    let key = trading_row_key(owner, table, &values).unwrap();
    json!({
        "action": "put", "expected_version": version, "document": {
            "key": key, "owner_user_id": owner, "logical_table": table,
            "schema_version": 1, "source": "native-trading", "row": row,
        },
    })
}
