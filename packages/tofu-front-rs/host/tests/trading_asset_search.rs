use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use tofu_api_contracts::generated_api_v1::TradingAssetSearch;
use tofu_front_host::{
    auth::AuthContext,
    routes::{
        trading_asset_search::{AssetSearchFuture, AssetSearchUnavailable, TradingAssetSearchPort},
        ApiStoragePort, NativeRoutes, RouteStorageError,
    },
};

struct NoStorage;

impl ApiStoragePort for NoStorage {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
        panic!("asset search never queries user data")
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("asset search never writes user data")
    }
}

#[derive(Default)]
struct Network(Mutex<Vec<(u64, String)>>);

impl TradingAssetSearchPort for Network {
    fn search<'a>(&'a self, owner: u64, term: &'a str) -> AssetSearchFuture<'a> {
        Box::pin(async move {
            self.0.lock().unwrap().push((owner, term.into()));
            if term == "offline" {
                return Err(AssetSearchUnavailable);
            }
            Ok(serde_json::from_value::<TradingAssetSearch>(json!({
                "results":[{"code":"000001","name":"平安银行","type":"股票","market":"SZ"}],
                "unavailable_sources":["funds"],
            }))
            .unwrap())
        })
    }
}

#[tokio::test]
async fn public_search_binds_the_owner_and_reports_partial_and_total_catalogue_failure() {
    let transport = Arc::new(Network::default());
    let routes =
        NativeRoutes::with_store(Arc::new(NoStorage)).with_trading_asset_search(transport.clone());
    let actor = |owner: i64| AuthContext {
        key_id: "asset-search".into(),
        name: "asset-search".into(),
        scopes: ["tasks", "agents:trading"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: None,
    };
    let request = |method, query: &'static str, owner| {
        let routes = &routes;
        let actor = actor(owner);
        async move {
            let response = routes
                .handle(
                    &method,
                    if method == Method::HEAD {
                        "/api/v4/trading/sim/search"
                    } else {
                        "/api/v4/trading/search"
                    },
                    Some(query),
                    &HeaderMap::new(),
                    Bytes::new(),
                    Some(&actor),
                    "asset-search",
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
            )
        }
    };
    assert_eq!(
        request(Method::GET, "q=000001", 8).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(Method::GET, "q=a&q=b", 7).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(Method::GET, "q=%20", 7).await.1["data"]["results"],
        json!([])
    );
    assert!(transport.0.lock().unwrap().is_empty());

    let (status, data) = request(Method::GET, "q=%20%30%30%30%30%30%31%26x%20", 7).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["data"]["results"][0]["market"], "SZ");
    assert_eq!(data["data"]["unavailable_sources"], json!(["funds"]));
    let (status, data) = request(Method::GET, "q=offline", 7).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(data["code"], "trading_search_unavailable");
    assert_eq!(request(Method::HEAD, "q=000001", 7).await.1, Value::Null);
    assert_eq!(
        *transport.0.lock().unwrap(),
        [
            (7, "000001&x".into()),
            (7, "offline".into()),
            (7, "000001".into()),
        ]
    );
}

#[derive(Default)]
struct History(std::sync::Mutex<Vec<(u64, String)>>);

impl tofu_front_host::routes::trading_provider_history::TradingProviderHistoryPort for History {
    fn history(
        &self,
        owner: u64,
        request: tofu_api_contracts::generated_api_v1::GetTradingProviderMarketHistoryParams,
    ) -> tofu_front_host::routes::trading_provider_history::ProviderHistoryFuture<'_> {
        Box::pin(async move {
            assert_eq!(
                request.market,
                tofu_api_contracts::generated_api_v1::TradingAssetMarket::Fund
            );
            assert_eq!(request.start_date, "2024-01-02");
            assert_eq!(request.end_date, "2024-01-05");
            self.0.lock().unwrap().push((owner, request.code.clone()));
            Ok(serde_json::from_value(json!({
                "code":request.code,"market":"fund","source":"eastmoney","price_basis":"published_nav",
                "history":[{"date":"2024-01-05","nav":1.2,"open":null,"acc_nav":null,"change_pct":null}],
            })).unwrap())
        })
    }
}

#[tokio::test]
async fn provider_history_returns_owned_fund_observations_in_the_canonical_http_envelope() {
    let port = Arc::new(History::default());
    let routes =
        NativeRoutes::with_store(Arc::new(NoStorage)).with_trading_provider_history(port.clone());
    let call = |owner: i64| {
        let routes = &routes;
        async move {
            let actor = AuthContext {
                key_id: "history".into(),
                name: "history".into(),
                scopes: ["tasks", "agents:trading"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(owner),
                account_user_id: owner.to_string(),
                tenant_id: None,
            };
            routes
                .handle(
                    &Method::GET,
                    "/api/v4/trading/market/history",
                    Some("code=000001&market=fund&start_date=2024-01-02&end_date=2024-01-05"),
                    &HeaderMap::new(),
                    Bytes::new(),
                    Some(&actor),
                    "history-fixture",
                )
                .await
                .unwrap()
        }
    };
    assert_eq!(call(8).await.status(), StatusCode::FORBIDDEN);
    assert!(port.0.lock().unwrap().is_empty());
    let response = call(7).await;
    assert_eq!(response.status(), StatusCode::OK);
    let data: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(data["data"]["price_basis"], "published_nav");
    assert_eq!(data["data"]["history"][0].get("open"), Some(&Value::Null));
    assert_eq!(*port.0.lock().unwrap(), [(7, "000001".into())]);
}
