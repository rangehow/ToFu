use super::{make_principal, new_temp_dir, Wave7MockStore};
use bytes::Bytes;
use http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tofu_front_host::{resource_egress, routes::NativeRoutes};
use tofu_resource_fabric::network::public_page::{
    PublicPage, PublicWebScope, PublicWebShare, PEER_PAGE_PATH,
};
use tofu_resource_fabric::network::relay_socket;

#[tokio::test]
async fn shared_public_page_traverses_the_owner_local_port_and_paired_queue() {
    exercise_public_web_share(PublicWebScope::Page, false).await;
}

#[tokio::test]
async fn shared_public_site_authorizes_other_paths_at_one_origin() {
    exercise_public_web_share(PublicWebScope::Site, false).await;
}

#[tokio::test]
async fn shared_public_site_is_available_to_an_authorized_peer_after_pairing() {
    exercise_public_web_share(PublicWebScope::Site, true).await;
}

async fn exercise_public_web_share(scope: PublicWebScope, paired_nodes: bool) {
    let directory = new_temp_dir("public-web");
    let store = Wave7MockStore::new();
    let target = "https://pages.example/article";
    let page = PublicPage::parse(target).unwrap();
    let share = PublicWebShare::for_request(page.clone(), scope).unwrap();
    let (share_operation, revoke_operation, endpoint) = match scope {
        PublicWebScope::Page => ("share_public_page", "revoke_public_page", target),
        PublicWebScope::Site => (
            "share_public_site",
            "revoke_public_site",
            "https://pages.example/from-chat",
        ),
    };
    let feature = scope.feature();
    let page_feature = PublicWebScope::Page.feature();
    store.records.lock().unwrap().extend([
        (
            ("desktop.node.v1".into(), "1:gpu-01".into()),
            (json!({
                "version":1,"owner":1,"nodeId":"gpu-01","state":"active",
                "credentialId":"bridge-1","name":"GPU"
            }), 1),
        ),
        (
            ("desktop.device_policy.v1".into(), "1".into()),
            (json!({
                "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
                "ceilings":{"gpu-01":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false}}
            }), 1),
        ),
    ]);
    let routes = NativeRoutes::with_store(store.clone());
    let _listener = resource_egress::Listener::bind(&directory.0, 1, Arc::clone(&routes), |pid| {
        pid == std::process::id()
    })
    .unwrap();
    let mut admin = make_principal(1, "owner", &["admin"], false);
    let mut attached = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let mut unrelated = make_principal(1, "bridge-2", &["agents:bridge"], false);
    let mut borrower = make_principal(1, "borrower-key", &["agents:bridge"], false);
    for principal in [&mut admin, &mut attached, &mut unrelated, &mut borrower] {
        principal.tenant_id = None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let mut agent = json!({
        "agent_id":"gpu-01", "protocol_version":3, "execution_slots":0, "active_command_ids":[],
        "protocol_features":{"resource_manifest":1,(page_feature):1}, "capabilities":{"egress":true},
        "manifest":{
            "schema":"tofu.node-manifest/v1",
            "node":{"id":"gpu-01","name":"GPU","kind":"server","platform":"linux","architecture":"x86_64","boot_id":"boot-1"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":now,"ttl_seconds":300},
            "network":{
                "exported_services":[{"service_id":"article","target":share.target(),"protocol":"https","bridge_kind":"service_relay"}],
                "reachability":[{
                    "source_node_id":"gpu-01","target":share.target(),"access_kind":"native","protocol":"https",
                    "state":"reachable","evidence_source":"probe","observed_at":now,"ttl_seconds":300,"revision":1
                }]
            }
        }
    });
    let poll = |principal, agent: Value, results: Value| {
        let routes = Arc::clone(&routes);
        let headers = headers.clone();
        async move {
            let envelope = json!({"agent":agent,"results":results,"streams":[]});
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/desktop/poll",
                    None,
                    &headers,
                    Bytes::from(envelope.to_string()),
                    Some(principal),
                    "shared-page-test",
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    agent["protocol_features"][feature] = json!(1);
    let mut manifest_update = agent.clone();
    let first = poll(&attached, agent.clone(), json!([])).await;
    assert_eq!(first["manifest_resync_required"], false, "{first}");
    agent.as_object_mut().unwrap().remove("manifest");

    let read = |owner, page| {
        let path = directory.0.clone();
        tokio::task::spawn_blocking(move || {
            let socket = relay_socket::connect(&path, Duration::from_secs(10))?;
            relay_socket::request(socket, owner, &page)
        })
    };
    let wrong_owner = read(2, page.clone()).await.unwrap();
    assert!(wrong_owner.is_err());
    let other_page = PublicPage::parse("https://pages.example/other").unwrap();
    assert!(read(1, other_page).await.unwrap().unwrap().is_none());
    assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());
    let reviewed_endpoint = share.page().target();
    let confirm_change = |operation| {
        let routes = Arc::clone(&routes);
        let headers = headers.clone();
        let owner = &admin;
        async move {
            let mut body = json!({"operation":operation,"endpoint":endpoint});
            if paired_nodes && operation == share_operation {
                body["paired_nodes"] = json!(true);
            }
            let created = routes
                .handle(
                    &Method::POST,
                    "/api/v4/resources/changes",
                    None,
                    &headers,
                    Bytes::from(body.to_string()),
                    Some(owner),
                    "shared-page-create",
                )
                .await
                .unwrap();
            let status = created.status();
            let bytes = created.into_body().collect().await.unwrap().to_bytes();
            assert!(status.is_success(), "{}", String::from_utf8_lossy(&bytes));
            let draft: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                draft["data"]["preview"]["intent"]["endpoint"],
                reviewed_endpoint
            );
            assert_eq!(
                draft["data"]["preview"]["intent"]["paired_nodes"]
                    .as_bool()
                    .unwrap_or_default(),
                paired_nodes && operation == share_operation,
            );
            let id = draft["data"]["id"].as_str().unwrap();
            let path = format!("/api/v4/resources/changes/{id}/confirm");
            let receipt = routes
                .handle(
                    &Method::POST,
                    &path,
                    None,
                    &headers,
                    Bytes::from_static(b"{}"),
                    Some(owner),
                    "shared-page-confirm",
                )
                .await
                .unwrap();
            let status = receipt.status();
            let bytes = receipt.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let receipt: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
        }
    };
    confirm_change(share_operation).await;
    // The grant includes later pairings only when the owner chose that
    // audience on the review. Binding a node name to an older credential fails.
    store.records.lock().unwrap().insert(
        ("desktop.node.v1".into(), "1:borrower".into()),
        (json!({"version":1,"owner":1,"nodeId":"borrower","state":"active","credentialId":"borrower-key","name":"Reader"}), 1),
    );
    let peer_call = |principal: super::AuthContext, node: &str| {
        let routes = Arc::clone(&routes);
        let headers = headers.clone();
        let request = json!({"node_id":node,"url":target});
        async move {
            let response = routes
                .handle(
                    &Method::POST,
                    PEER_PAGE_PATH,
                    None,
                    &headers,
                    Bytes::from(request.to_string()),
                    Some(&principal),
                    "shared-peer-page",
                )
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    assert_eq!(
        peer_call(unrelated.clone(), "borrower").await.0,
        StatusCode::FORBIDDEN
    );
    let mut foreign = borrower.clone();
    foreign.owner_user_id = Some(2);
    assert_eq!(
        peer_call(foreign, "borrower").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        peer_call(attached.clone(), "gpu-01").await.0,
        StatusCode::NOT_FOUND
    );
    if !paired_nodes {
        assert_eq!(
            peer_call(borrower.clone(), "borrower").await.0,
            StatusCode::NOT_FOUND
        );
    }
    let other_port = PublicPage::parse("https://pages.example:8443/article").unwrap();
    assert!(read(1, other_port).await.unwrap().unwrap().is_none());
    let fetch = read(1, page.clone());
    assert_eq!(
        poll(&unrelated, agent.clone(), json!([])).await["commands"],
        json!([])
    );
    let next_command = || async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let poll_result = poll(&attached, agent.clone(), json!([])).await;
                if let Some(command) = poll_result["commands"]
                    .as_array()
                    .and_then(|items| items.first())
                {
                    break command.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    };
    let command = next_command().await;
    assert_eq!(command["type"], "egress_http");
    assert_eq!(
        command["params"],
        json!({"target":feature,"method":"GET","url":target})
    );
    assert_eq!(command["home_tiers"]["egress"], true);
    poll(&attached, agent.clone(), json!([{"id":command["id"],"error":null,"result":{
        "status":200,"content_type":"text/plain","location":null,"body_b64":"ZnJvbSBub2Rl","truncated":false
    }}])).await;
    let reply = fetch.await.unwrap().unwrap().unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body_b64, "ZnJvbSBub2Rl");

    if paired_nodes {
        use super::{
            send_raw, serve, AuthGate, AuthMode, Config, FrontHost, HashMap, TcpListener,
            TestValidator,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = FrontHost::new(Config {
            listen: address,
            upstream: "http://127.0.0.1:1".parse().unwrap(),
            static_root: directory.0.clone(),
            index_file: directory.0.join("index.html"),
            push_secret: None,
            push_bridge: None,
            proxy_secret: None,
        })
        .unwrap()
        .with_auth(Arc::new(AuthGate::with_policy(
            Arc::new(TestValidator {
                tokens: HashMap::from([("wire-token".into(), borrower.clone())]),
            }),
            AuthMode::MultiUser,
            false,
        )))
        .with_native_routes(Arc::clone(&routes));
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let front = tokio::spawn(async move {
            let _ = serve(listener, host, stopped).await;
        });
        let payload = json!({"node_id":"borrower","url":target}).to_string();
        assert_eq!(
            send_raw(address, "POST", PEER_PAGE_PATH, &[], payload.as_bytes())
                .await
                .0,
            401
        );
        let fetching = tokio::spawn(async move {
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &[
                    ("X-Bridge-Secret", "wire-token"),
                    ("Content-Type", "application/json"),
                ],
                payload.as_bytes(),
            )
            .await
        });
        let command = next_command().await;
        assert_eq!(
            command["params"],
            json!({"target":feature,"method":"GET","url":target})
        );
        poll(&attached, agent.clone(), json!([{"id":command["id"],"error":null,"result":{
            "status":200,"content_type":"text/plain","location":null,"body_b64":"ZnJvbSBub2Rl","truncated":false
        }}])).await;
        let (status, headers, reply) = fetching.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(reply["body_b64"], "ZnJvbSBub2Rl");
        stop.send(()).unwrap();
        front.await.unwrap();

        let mut source = manifest_update.clone();
        source["agent_id"] = json!("borrower");
        source["capabilities"] = json!({});
        source["manifest"]["node"]["id"] = json!("borrower");
        source["manifest"]["node"]["boot_id"] = json!("borrower-boot");
        source["manifest"]["network"]["exported_services"] = json!([]);
        source["manifest"]["network"]["reachability"] = json!([{
            "source_node_id":"borrower","target":target,"access_kind":"native","protocol":"https",
            "state":"policy_denied","evidence_source":"probe","observed_at":now,
            "ttl_seconds":300,"revision":1,"http_status":403
        }]);
        let observed = poll(&borrower, source, json!([])).await;
        assert_eq!(observed["manifest_resync_required"], false);
        assert_eq!(
            peer_call(borrower.clone(), "borrower").await.0,
            StatusCode::NOT_FOUND
        );
    }

    if scope == PublicWebScope::Site {
        let mut old_agent = agent.clone();
        old_agent["protocol_features"]
            .as_object_mut()
            .unwrap()
            .remove(feature);
        poll(&attached, old_agent, json!([])).await;
        assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());

        manifest_update["manifest"]["inventory"]["generation"] = json!(2);
        manifest_update["manifest"]["network"]["reachability"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "source_node_id":"gpu-01","target":target,"access_kind":"native","protocol":"https",
                "state":"policy_denied","evidence_source":"probe","observed_at":now,
                "ttl_seconds":300,"revision":2,"http_status":403
            }));
        let updated = poll(&attached, manifest_update, json!([])).await;
        assert_eq!(updated["manifest_resync_required"], false, "{updated}");
        assert!(read(1, page.clone()).await.unwrap().unwrap().is_none());
    }

    confirm_change(revoke_operation).await;
    assert_eq!(
        peer_call(borrower.clone(), "borrower").await.0,
        StatusCode::NOT_FOUND
    );
    assert!(read(1, page).await.unwrap().unwrap().is_none());
    assert_eq!(
        poll(&attached, agent, json!([])).await["commands"],
        json!([])
    );
}
