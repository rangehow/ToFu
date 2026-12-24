//! Browser-facing Paper Stop using a real owned worker and loopback HTTP provider.
use super::*;
use http_body_util::BodyExt;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;
use tokio::sync::oneshot;

const REPORT: &str = "# Completed report\n\nThe provider supplied this text.";

#[derive(Debug, Eq, PartialEq)]
enum ProviderExit {
    ClientClosed,
    SentResult,
}

struct Provider {
    address: SocketAddr,
    received: oneshot::Receiver<()>,
    complete: oneshot::Sender<()>,
    exit: tokio::task::JoinHandle<ProviderExit>,
}

async fn provider() -> Provider {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (started, received) = oneshot::channel();
    let (complete, release) = oneshot::channel();
    let exit = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("POST /chat/completions "), "{line}");
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut body = vec![0; length.expect("provider request length")];
        stream.read_exact(&mut body).await.unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], "mock-gpt");
        started.send(()).unwrap();
        let mut byte = [0; 1];
        tokio::select! {
            result = stream.read(&mut byte) => {
                assert_eq!(result.unwrap(), 0, "the worker must close its held connection");
                ProviderExit::ClientClosed
            }
            _ = release => {
                let body = json!({"model":"mock-gpt","choices":[{"message":{"role":"assistant","content":REPORT},"finish_reason":"stop"}]}).to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
                ProviderExit::SentResult
            }
        }
    });
    Provider {
        address,
        received,
        complete,
        exit,
    }
}

async fn request(
    routes: &NativeRoutes,
    principal: &AuthContext,
    method: Method,
    path: &str,
    query: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let response = routes
        .handle(
            &method,
            path,
            query,
            &headers,
            Bytes::from(body.to_string()),
            Some(principal),
            "paper-stop-fixture",
        )
        .await
        .expect("native Paper route");
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn start(
    routes: &NativeRoutes,
    principal: &AuthContext,
    paper_hash: &str,
    provider: Provider,
) -> (
    String,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<ProviderExit>,
) {
    let (status, value) = request(
        routes,
        principal,
        Method::POST,
        "/api/v4/paper/report/start",
        None,
        json!({"paper_hash":paper_hash,"lang":"en","text":"An isolated paper fixture","model":"mock-gpt"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let task_id = value["data"]["task_id"].as_str().unwrap().to_owned();
    tokio::time::timeout(Duration::from_secs(5), provider.received)
        .await
        .expect("the native worker reached the local provider")
        .unwrap();
    (task_id, provider.complete, provider.exit)
}

#[tokio::test]
async fn paper_stop_arbitrates_with_native_report_completion() {
    let root = new_temp_dir("paper-report-stop");
    let store = Wave8MockStore::new();
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(root.0.join("data"))
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let owner = make_principal(1, "paper-stop-owner", &["admin"]);
    let foreign = make_principal(2, "paper-stop-foreign", &["admin"]);
    let mut other_tenant = owner.clone();
    other_tenant.tenant_id = Some("other".to_owned());

    let running_provider = provider().await;
    store.set_mock_provider(&format!("http://{}", running_provider.address));
    let (task_id, held_response, provider_exit) = start(
        &routes,
        &owner,
        "a27ee676d920217a1b5ec92e32790fa2",
        running_provider,
    )
    .await;
    let abort = format!("/api/v4/paper/report/abort/{task_id}");
    for wrong_scope in [&foreign, &other_tenant] {
        let (status, _) =
            request(&routes, wrong_scope, Method::POST, &abort, None, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let ((status, result), (duplicate_status, duplicate)) = tokio::join!(
        request(&routes, &owner, Method::POST, &abort, None, json!({})),
        request(&routes, &owner, Method::POST, &abort, None, json!({})),
    );
    assert_eq!(duplicate_status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["data"], result["data"]);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["data"], json!({"aborted":true,"task_id":task_id}));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), provider_exit)
            .await
            .unwrap()
            .unwrap(),
        ProviderExit::ClientClosed,
    );
    drop(held_response);
    let (_, repeat) = request(&routes, &owner, Method::POST, &abort, None, json!({})).await;
    assert_eq!(repeat["data"], result["data"]);
    let query = format!("task_id={task_id}");
    let (_, stopped) = request(
        &routes,
        &owner,
        Method::GET,
        "/api/v4/paper/report/poll",
        Some(&query),
        Value::Null,
    )
    .await;
    assert_eq!(stopped["data"]["status"], "aborted");
    assert_eq!(stopped["data"]["workerActive"], false);
    assert!(stopped["data"].get("report").is_none());

    let completing_provider = provider().await;
    store.set_mock_provider(&format!("http://{}", completing_provider.address));
    let (task_id, send_response, provider_exit) = start(
        &routes,
        &owner,
        "bb2ed676d920217a1b5ec92e32790e9a",
        completing_provider,
    )
    .await;
    send_response.send(()).unwrap();
    assert_eq!(provider_exit.await.unwrap(), ProviderExit::SentResult);
    let query = format!("task_id={task_id}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        let (_, result) = request(
            &routes,
            &owner,
            Method::GET,
            "/api/v4/paper/report/poll",
            Some(&query),
            Value::Null,
        )
        .await;
        if result["data"]["status"] == "done" {
            break result["data"].clone();
        }
        assert!(Instant::now() < deadline, "{result}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(completed["report"], REPORT);
    let abort = format!("/api/v4/paper/report/abort/{task_id}");
    let (status, result) = request(&routes, &owner, Method::POST, &abort, None, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    let (_, after_stop) = request(
        &routes,
        &owner,
        Method::GET,
        "/api/v4/paper/report/poll",
        Some(&query),
        Value::Null,
    )
    .await;
    assert_eq!(after_stop["data"], completed);
}

#[tokio::test]
async fn podcast_stop_requires_the_original_owner_tenant_and_task_kind() {
    let root = new_temp_dir("paper-podcast-stop-scope");
    let store = Wave8MockStore::new();
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(root.0.join("data"))
        .with_task_execution(Arc::new(LoopbackHeadlessExecutionPort));
    let owner = make_principal(1, "podcast-key", &["admin"]);
    let foreign = make_principal(2, "foreign-podcast-key", &["admin"]);
    let mut other_tenant = owner.clone();
    other_tenant.tenant_id = Some("other".to_owned());
    let provider = provider().await;
    let model = json!({"creator_id":"local","model_id":"mock-gpt"});
    *store.model_routing_doc.lock().unwrap() = Some(json!({
        "contract_version":"tofu.model-routing/v2","revision":1,
        "creators":[{"creator_id":"local","name":"Local"}],
        "models":[{"creator_id":"local","model_id":"mock-gpt","display_name":"Fixture",
            "capabilities":["text"],"context_window":8192}],
        "providers":[{"provider_id":"fixture","name":"Local fixture","scope":"local"}],
        "provider_accesses":[{"provider_access_id":"fixture","provider_id":"fixture","enabled":true,"quota_policy":{}}],
        "connections":[{"connection_id":"fixture","provider_access_id":"fixture",
            "base_url":format!("http://{}",provider.address),"protocol":"openai","priority":1,"enabled":true}],
        "credentials":[{"credential_id":"fixture","provider_access_id":"fixture","kind":"local_identity",
            "enabled":true,"secret_reference":"","authorization":{"connection_ids":["fixture"],"models":[model]},"quota_policy":{}}],
        "offerings":[{"offering_id":"fixture","provider_access_id":"fixture","identity_state":"confirmed",
            "model":model,"capabilities":["text"],"context_window":8192,"enabled":true,"stale":false,"priority":1,
            "actual_pricing":{"currency":"USD","input":0,"output":0}}],
        "deployments":[{"deployment_id":"fixture","offering_id":"fixture","connection_id":"fixture",
            "wire_model_id":"mock-gpt","priority":1,"max_output_tokens":4096,"identity_confidence":"high","probe_status":"passed"}],
        "revocation_history":[],
    }));
    let hash = "faa1d6e7d920217a1b5ec92e32790e9a";
    store.records.lock().unwrap().insert(
        ("paper-report-fixture".into(), format!("1:{hash}:en")),
        (json!({"report":{"report":REPORT,"lang":"en","meta":{}}}), 1),
    );
    let (status, started) = request(
        &routes,
        &owner,
        Method::POST,
        "/api/v4/paper/podcast/start",
        None,
        json!({"paper_hash":hash,"mode":"short","lang":"en","voice":"alloy","model":"mock-gpt"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let id = started["data"]["task_id"]
        .as_str()
        .expect("Podcast task ID");
    tokio::time::timeout(Duration::from_secs(5), provider.received)
        .await
        .unwrap()
        .unwrap();
    let abort = format!("/api/v4/paper/podcast/abort/{id}");
    for principal in [&foreign, &other_tenant] {
        let (status, denied) =
            request(&routes, principal, Method::POST, &abort, None, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    }
    let (status, denied) = request(
        &routes,
        &owner,
        Method::POST,
        &format!("/api/v4/paper/report/abort/{id}"),
        None,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
    let (_, still_running) = request(
        &routes,
        &owner,
        Method::GET,
        "/api/v4/paper/podcast/poll",
        Some(&format!("task_id={id}")),
        Value::Null,
    )
    .await;
    assert_eq!(still_running["data"]["status"], "running");
    assert!(!provider.exit.is_finished());
    let (status, confirmed) = request(&routes, &owner, Method::POST, &abort, None, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["data"]["task_id"], id);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), provider.exit)
            .await
            .unwrap()
            .unwrap(),
        ProviderExit::ClientClosed
    );
    drop(provider.complete);
}
