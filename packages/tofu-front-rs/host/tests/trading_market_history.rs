use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_contracts::utc::format_utc_iso8601;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_storage_client::contract::{trading_list_limit, trading_market_archive, TRADING_LIST};

struct ArchiveStore {
    rows: Vec<Value>,
    queries: AtomicUsize,
}

impl ApiStoragePort for ArchiveStore {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(operation, TRADING_LIST);
        assert_eq!(payload["user_id"], 7);
        let archive = trading_market_archive();
        assert_eq!(
            payload["filters"],
            json!({"logical_table":archive.table,"owner_user_id":archive.owner})
        );
        let prefix = payload["key_prefix"].as_str().unwrap();
        let unsigned = archive.legacy_id_key(7).unwrap();
        let signed = archive.legacy_id_key(-7).unwrap();
        assert!(
            archive.symbol_prefix("FUND").as_deref() == Some(prefix)
                || (unsigned.starts_with(prefix) && prefix.ends_with("Wz"))
                || (signed.starts_with(prefix) && prefix.ends_with("Wy0"))
        );
        assert_eq!(payload["limit"], trading_list_limit());
        self.queries.fetch_add(1, Ordering::Relaxed);
        let after = payload
            .get("after_key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(Value::Array(
            self.rows
                .iter()
                .filter(|row| {
                    let key = row["document"]["key"].as_str().unwrap();
                    key.starts_with(prefix) && key > after
                })
                .take(trading_list_limit())
                .cloned()
                .collect(),
        ))
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("market history must never write")
    }
}

fn archive_fixture(count: usize, corrupt: bool) -> Arc<ArchiveStore> {
    let archive = trading_market_archive();
    let mut rows: Vec<_> = (0..count).map(|day| {
        let timestamp = format_utc_iso8601(946_684_800 + 86_400 * day as i64);
        let (date, _) = timestamp.split_once('T').unwrap();
        let key = archive.row_key("FUND", date).unwrap();
        json!({"version":1,"document":{
            "key":key,"logical_table":archive.table,"owner_user_id":archive.owner,"schema_version":1,
            "row":{"symbol":"FUND","date":date,"nav":(day + 10) as f64,"acc_nav":11,"change_pct":-0.25,"open":0},
        }})
    }).collect();
    for (id, date, price) in [
        (-7, "1999-12-30", 8),
        (7, "1999-12-31", 9),
        (11, "2000-01-01", 999),
    ] {
        rows.push(json!({"version":1, "document":{
            "key":archive.legacy_id_key(id).unwrap(),"logical_table":archive.table,
            "owner_user_id":archive.owner,"schema_version":1,
            "row":{"id":id,"symbol":"FUND","date":date,"nav":price,"open":0},
        }}));
    }
    rows.sort_unstable_by(|first, second| {
        first["document"]["key"]
            .as_str()
            .cmp(&second["document"]["key"].as_str())
    });
    if corrupt {
        rows[0]["document"]["owner_user_id"] = json!(7);
    }
    Arc::new(ArchiveStore {
        rows,
        queries: AtomicUsize::new(0),
    })
}

fn principal(owner: i64) -> AuthContext {
    AuthContext {
        key_id: "market-fixture".into(),
        name: "market-fixture".into(),
        scopes: BTreeSet::from(["tasks".into(), "agents:trading".into()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: None,
    }
}

async fn request(
    routes: &NativeRoutes,
    method: Method,
    query: &str,
    actor: &AuthContext,
) -> (StatusCode, Bytes) {
    let response = routes
        .handle(
            &method,
            "/api/v4/trading/nav_history",
            Some(query),
            &HeaderMap::new(),
            Bytes::new(),
            Some(actor),
            "trading-market-fixture",
        )
        .await
        .expect("native market archive route");
    (
        response.status(),
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

#[tokio::test]
async fn trading_history_reads_archive_pages_and_publishes_only_the_requested_dates() {
    let store = archive_fixture(trading_list_limit() + 2, false);
    let routes = NativeRoutes::with_store(store.clone());
    let query = "code=FUND&start_date=1999-12-30&end_date=2000-01-02";
    let actor = principal(7);
    let (status, body) = request(&routes, Method::GET, query, &actor).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(store.queries.load(Ordering::Relaxed), 4);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["data"],
        json!({
            "code":"FUND","source":"retained_archive","history":[
                {"date":"1999-12-30","nav":8.0,"open":null,"acc_nav":null,"change_pct":null},
                {"date":"1999-12-31","nav":9.0,"open":null,"acc_nav":null,"change_pct":null},
                {"date":"2000-01-01","nav":10.0,"open":null,"acc_nav":11.0,"change_pct":-0.25},
                {"date":"2000-01-02","nav":11.0,"open":null,"acc_nav":11.0,"change_pct":-0.25}
            ]
        })
    );
    let (status, body) = request(&routes, Method::HEAD, query, &actor).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn trading_history_rejects_invalid_queries_and_corrupt_archive_scope() {
    let store = archive_fixture(1, true);
    let routes = NativeRoutes::with_store(store.clone());
    let date_query = "code=FUND&start_date=2000-01-01&end_date=2000-01-02";
    assert_eq!(
        request(&routes, Method::GET, date_query, &principal(8))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let actor = principal(7);
    for bad in [
        "code=FUND&start_date=2023-02-29&end_date=2023-03-01",
        "code=FUND&start_date=2000-01-01",
        "code=FUND&start_date=2000-01-01&end_date=2000-01-02&days=365",
        "code=FUND&days=-1",
    ] {
        assert_eq!(
            request(&routes, Method::GET, bad, &actor).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(store.queries.load(Ordering::Relaxed), 0);
    let (status, body) = request(&routes, Method::GET, date_query, &actor).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(std::str::from_utf8(&body)
        .unwrap()
        .contains("trading_market_history_integrity"));
}
