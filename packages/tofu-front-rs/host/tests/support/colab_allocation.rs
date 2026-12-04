use super::{make_principal, new_temp_dir, resource_change_request, Wave7MockStore};
use http::{header::LOCATION, HeaderMap, Method, StatusCode};
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use tofu_front_host::{
    auth::AuthContext,
    routes::{
        colab::{ColabBody, ColabNetworkError, ColabReply, ColabRequest, ColabTransport},
        NativeRoutes,
    },
};

#[derive(Default)]
struct Google {
    creates: Mutex<Vec<(String, String, Value)>>,
    specs_reads: AtomicUsize,
    operation_reads: AtomicUsize,
    runtime_ready: AtomicBool,
}

fn spec(variant: &str, accelerator: &str) -> Value {
    json!({"variant": variant, "accelerator": accelerator, "shape":"SHAPE_STANDARD"})
}

impl ColabTransport for Google {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: ColabRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(owner, 1);
            assert_eq!(
                bearer,
                (request.url.host_str() == Some("colaboratory.googleapis.com")).then_some("access")
            );
            let ok = |body| {
                Ok(ColabReply {
                    status: StatusCode::OK,
                    body,
                })
            };
            let not_found = || {
                Ok(ColabReply {
                    status: StatusCode::NOT_FOUND,
                    body: json!({}),
                })
            };
            match (request.url.path(), request.body) {
                ("/token", ColabBody::Form(_)) => ok(json!({
                    "access_token":"access", "refresh_token":"refresh", "expires_in":3600,
                    "token_type":"Bearer", "scope":"https://www.googleapis.com/auth/colaboratory"
                })),
                ("/v1beta/runtimes", ColabBody::Empty) => {
                    let mut runtimes = vec![
                        json!({"name":"runtimes/cpu", "runtimeSpec":spec("VARIANT_CPU","NONE")}),
                    ];
                    if self.runtime_ready.load(Ordering::SeqCst) {
                        let creates = self.creates.lock().unwrap();
                        runtimes.push(json!({
                            "name":format!("runtimes/{}",creates[0].0), "runtimeSpec":spec("VARIANT_GPU","T4"),
                            "connectionInfo":{"token":"private-proxy-token","url":"https://private-runtime.example"},
                        }));
                    }
                    ok(json!({"runtimes":runtimes}))
                }
                ("/v1beta/runtimespecs", ColabBody::Empty) => {
                    self.specs_reads.fetch_add(1, Ordering::SeqCst);
                    ok(json!({"runtimeSpecs":[
                        {"key":spec("VARIANT_GPU","A100"),"eligible": false},
                        {"key":spec("VARIANT_GPU","T4"),"eligible": true},
                        {"key":spec("VARIANT_GPU","L4"),"eligible": true},
                    ]}))
                }
                ("/v1beta/runtimes", ColabBody::Json(body)) => {
                    let query: std::collections::HashMap<_, _> =
                        request.url.query_pairs().collect();
                    let mut creates = self.creates.lock().unwrap();
                    let identity = (
                        query["runtimeId"].to_string(),
                        query["requestId"].to_string(),
                        body,
                    );
                    assert!(identity.0.starts_with("tofu-"));
                    assert_eq!(identity.1.len(), 36);
                    assert_eq!(identity.1.as_bytes()[14], b'4');
                    assert!(b"89ab".contains(&identity.1.as_bytes()[19]));
                    if let Some(prior) = creates.first() {
                        assert_eq!(
                            prior, &identity,
                            "a restart must preserve the exact approved cloud request"
                        );
                    }
                    creates.push(identity);
                    if creates.len() == 1 {
                        // The provider accepted the identity but the reply was lost.
                        return Err(ColabNetworkError);
                    }
                    ok(json!({"name":"operations/assignment/mock-1", "done":false}))
                }
                ("/v1/operations/assignment/mock-1", ColabBody::Empty) => {
                    self.operation_reads.fetch_add(1, Ordering::SeqCst);
                    ok(json!({"name":"operations/assignment/mock-1", "done":false}))
                }
                (path, ColabBody::Empty) if path.starts_with("/v1beta/runtimes/tofu-") => {
                    if !self.runtime_ready.load(Ordering::SeqCst) {
                        return not_found();
                    }
                    let creates = self.creates.lock().unwrap();
                    assert_eq!(path, format!("/v1beta/runtimes/{}", creates[0].0));
                    ok(json!({"name":format!("runtimes/{}",creates[0].0),
                        "runtimeSpec":spec("VARIANT_GPU","T4"),
                        "connectionInfo":{"token":"private-proxy-token","url":"https://private-runtime.example"},
                    }))
                }
                _ => panic!("unexpected provider route {}", request.url),
            }
        })
    }
}

async fn connect(routes: &NativeRoutes, principal: &AuthContext) {
    let (status, body) = resource_change_request(
        routes,
        Method::POST,
        "/api/v4/resources/colab/oauth/authorize",
        principal,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let authorization =
        url::Url::parse(body["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let state = authorization
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1;
    let query = format!("state={state}&code=fixture");
    let response = routes
        .handle(
            &Method::GET,
            "/api/v4/resources/colab/oauth/callback",
            Some(&query),
            &HeaderMap::new(),
            bytes::Bytes::new(),
            Some(principal),
            "oauth",
        )
        .await
        .unwrap();
    assert_eq!(response.headers()[LOCATION], "/#/devices/colab");
}

async fn draft(routes: &NativeRoutes, principal: &AuthContext, requirements: Value) -> String {
    let (status, body) = resource_change_request(
        routes,
        Method::POST,
        "/api/v4/resources/changes",
        principal,
        json!({"operation":"prepare_colab","requirements":requirements}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    format!(
        "/api/v4/resources/changes/{}",
        body["data"]["id"].as_str().unwrap()
    )
}

#[tokio::test]
async fn colab_reuses_without_creation_and_reconciles_only_the_approved_google_request() {
    let dir = new_temp_dir("colab-allocation");
    std::fs::create_dir_all(dir.0.join("config")).unwrap();
    std::fs::write(
        dir.0.join("config/colab-oauth.json"),
        json!({
            "client_id":"client", "client_secret":"secret",
            "redirect_uri":"https://tofu.example/api/v4/resources/colab/oauth/callback",
        })
        .to_string(),
    )
    .unwrap();

    let store = Wave7MockStore::new();
    let google = Arc::new(Google::default());
    let make_routes = || {
        NativeRoutes::with_store(store.clone())
            .with_colab_transport(google.clone())
            .with_data_dir(dir.0.clone())
    };
    let owner = make_principal(1, "admin", &["admin"], false);
    let outside = make_principal(2, "outside", &["admin"], false);
    let reader = make_principal(1, "reader", &["capabilities"], false);
    let routes = make_routes();
    connect(&routes, &owner).await;

    let reuse = draft(&routes, &reader, json!({})).await;
    let (status, reused) = resource_change_request(
        &routes,
        Method::POST,
        &format!("{reuse}/prepare"),
        &owner,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reused}");
    assert_eq!(reused["data"]["state"], "applied");
    assert_eq!(reused["data"]["colab"]["runtime"], "runtimes/cpu");
    assert_eq!(reused["data"]["colab"]["outcome"], "reused");
    assert_eq!(
        google.specs_reads.load(Ordering::SeqCst),
        0,
        "reusable compute needs no allocation spec lookup"
    );
    assert!(google.creates.lock().unwrap().is_empty());

    let allocation = draft(&routes, &reader, json!({"accelerator":"T4"})).await;
    let prepare = format!("{allocation}/prepare");
    let confirm = format!("{allocation}/confirm");
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &owner, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &prepare, &outside, json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &prepare, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, offer) =
        resource_change_request(&routes, Method::POST, &prepare, &owner, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{offer}");
    assert_eq!(offer["data"]["state"], "colab_offered");
    assert_eq!(offer["data"]["colab"]["spec"], spec("VARIANT_GPU", "T4"));
    assert!(google.creates.lock().unwrap().is_empty());
    assert_eq!(
        resource_change_request(&routes, Method::POST, &confirm, &reader, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let (status, err) =
        resource_change_request(&routes, Method::POST, &confirm, &owner, json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{err}");
    assert_eq!(google.creates.lock().unwrap().len(), 1);
    drop(routes);

    let restarted = make_routes();
    let (status, pending) =
        resource_change_request(&restarted, Method::GET, &allocation, &owner, json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending["data"]["state"], "applying");
    assert_eq!(
        google.creates.lock().unwrap().len(),
        1,
        "status reads are local"
    );
    let (status, pending) =
        resource_change_request(&restarted, Method::POST, &confirm, &owner, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert_eq!(pending["data"]["state"], "applying");
    assert_eq!(google.creates.lock().unwrap().len(), 2);
    assert_eq!(
        google.creates.lock().unwrap()[0].2,
        json!({"runtimeSpec":spec("VARIANT_GPU","T4")})
    );
    assert_eq!(
        resource_change_request(&restarted, Method::POST, &confirm, &owner, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        google.creates.lock().unwrap().len(),
        2,
        "a known operation is polled, not recreated"
    );
    assert_eq!(google.operation_reads.load(Ordering::SeqCst), 1);
    google.runtime_ready.store(true, Ordering::SeqCst);
    let (status, settled) =
        resource_change_request(&restarted, Method::POST, &confirm, &owner, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["data"]["state"], "applied");
    assert_eq!(settled["data"]["colab"]["outcome"], "created");
    assert!(!settled.to_string().contains("private-runtime"));
    assert!(!settled.to_string().contains("private-proxy-token"));

    let fresh = draft(&restarted, &reader, json!({"accelerator":"L4"})).await;
    assert_eq!(
        resource_change_request(
            &restarted,
            Method::POST,
            &format!("{fresh}/prepare"),
            &owner,
            json!({})
        )
        .await
        .1["data"]["state"],
        "colab_offered"
    );
    connect(&restarted, &owner).await;
    let approval = resource_change_request(
        &restarted,
        Method::POST,
        &format!("{fresh}/confirm"),
        &owner,
        json!({}),
    )
    .await;
    assert_eq!(approval.0, StatusCode::CONFLICT);
    assert_eq!(approval.1["code"], "colab_grant_changed");
    assert_eq!(google.creates.lock().unwrap().len(), 2);
}
