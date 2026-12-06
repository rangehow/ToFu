use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use tofu_contracts::generated_api_v1::TradingAssetSearch;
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
