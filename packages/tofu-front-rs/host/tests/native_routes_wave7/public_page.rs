use super::{make_principal, new_temp_dir, Wave7MockStore};
use bytes::Bytes;
use http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tofu_front_host::{
    resource_egress,
    routes::{ApiStoragePort, NativeRoutes, RouteStorageError},
};
use tofu_resource_fabric::network::public_page::{
    PublicPage, PublicWebRead, PublicWebScope, PublicWebShare, PEER_PAGE_PATH, STREAM_COMMAND,
    STREAM_FEATURE, STREAM_MEDIA_TYPE,
};
use tofu_resource_fabric::network::relay_socket;

pub(super) struct NodeListReads {
    pub(super) store: Arc<Wave7MockStore>,
    pub(super) count: AtomicUsize,
    pub(super) config_reads: AtomicUsize,
}

impl ApiStoragePort for NodeListReads {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "record.list" && payload["namespace"] == "desktop.node.v1" {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
        if operation == "record.get"
            && payload["namespace"] == tofu_resource_fabric::registered::CONFIG_NAMESPACE
        {
            self.config_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.store.query(operation, payload)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.store.command(operation, payload, command_id)
    }
}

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
    let routes = NativeRoutes::with_store(super::desktop_presence::with_bridge_credentials(
        store.clone(),
        1,
        "",
        &["bridge-1", "standby-key"],
    ));
    let _listener = resource_egress::Listener::bind(&directory.0, 1, Arc::clone(&routes), |pid| {
        pid == std::process::id()
    })
    .unwrap();
    let mut admin = make_principal(1, "owner", &["admin"], false);
    let mut attached = make_principal(1, "bridge-1", &["agents:bridge"], false);
    let mut unrelated = make_principal(1, "bridge-2", &["agents:bridge"], false);
    let mut borrower = make_principal(1, "borrower-key", &["agents:bridge"], false);
    let mut standby = make_principal(1, "standby-key", &["agents:bridge"], false);
    for principal in [
        &mut admin,
        &mut attached,
        &mut unrelated,
        &mut borrower,
        &mut standby,
    ] {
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
    agent["protocol_features"][STREAM_FEATURE] = json!(1);
    let first = poll(&attached, agent.clone(), json!([])).await;
    assert_eq!(first["manifest_resync_required"], false, "{first}");
    agent.as_object_mut().unwrap().remove("manifest");

    let read = |owner, page| {
        let path = directory.0.clone();
        tokio::task::spawn_blocking(move || {
            let liveness = Duration::from_secs_f64(
                tofu_front_host::desktop_domain::config::connected_window_s(),
            );
            let socket = relay_socket::connect(&path, liveness + Duration::from_secs(10))?;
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
            assert_eq!(
                status,
                StatusCode::CREATED,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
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
            static_root: directory.0.clone(),
            index_file: directory.0.join("index.html"),
        })
        .unwrap()
        .with_auth(Arc::new(AuthGate::with_policy(
            Arc::new(TestValidator {
                tokens: HashMap::from([
                    ("wire-token".into(), borrower.clone()),
                    ("wire-provider".into(), attached.clone()),
                    ("wire-standby".into(), standby.clone()),
                ]),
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

        use tofu_resource_fabric::network::public_page::{PublicPageHead, MAX_REPLY_BYTES};
        for complete in [true, false] {
            let consumer = tokio::spawn(request_stream(address, target));
            let command = next_command().await;
            assert_eq!(command["type"], STREAM_COMMAND, "{command}");
            assert_eq!(
                command["params"],
                json!({"target":feature,"method":"GET","url":target})
            );
            let path = format!(
                "/api/desktop/workspace-stream/{}",
                command["id"].as_str().unwrap()
            );
            assert_eq!(
                send_raw(
                    address,
                    "PUT",
                    &path,
                    &[("X-Bridge-Secret", "wire-token")],
                    b"foreign"
                )
                .await
                .0,
                404,
            );
            let payload: Vec<_> = (0..MAX_REPLY_BYTES * 2)
                .map(|offset| (offset % 251) as u8)
                .collect();
            let head = PublicPageHead {
                status: 200,
                content_type: "application/octet-stream".into(),
                location: None,
                content_length: Some(payload.len() as u64),
            };
            let mut expected = head.encode().unwrap();
            expected.extend(&payload);
            let upload_bytes = expected.clone();
            let upload = tokio::spawn(async move {
                send_raw(
                    address,
                    "PUT",
                    &path,
                    &[("X-Bridge-Secret", "wire-provider")],
                    &upload_bytes,
                )
                .await
            });
            let mut body = consumer.await.unwrap();
            let mut received = Vec::new();
            while received.len() < expected.len() {
                let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
                received.extend_from_slice(&data);
            }
            assert_eq!(received, expected);
            assert_eq!(upload.await.unwrap().0, 204);

            // The bytes alone do not prove that the provider completed its read.
            poll(
                &attached,
                agent.clone(),
                json!([{
                    "id":command["id"], "error":null, "result":{"complete":complete}
                }]),
            )
            .await;
            let remaining = body.frame().await;
            if complete {
                assert!(remaining.is_none());
            } else {
                assert!(remaining.unwrap().is_err());
            }
        }

        // Both live nodes have previously proved reachability. Select the
        // next eligible provider only after a connection failure receipt.
        let standby_record = ("desktop.node.v1".into(), "1:gpu-02".into());
        {
            let mut records = store.records.lock().unwrap();
            records.insert(
                standby_record.clone(),
                (
                    json!({
                        "version":1,"owner":1,"nodeId":"gpu-02","state":"active",
                        "credentialId":"standby-key","name":"Standby"
                    }),
                    1,
                ),
            );
            let (policy, _) = records
                .get_mut(&("desktop.device_policy.v1".into(), "1".into()))
                .unwrap();
            policy["ceilings"]["gpu-02"] = policy["ceilings"]["gpu-01"].clone();
        }
        let mut standby_agent = manifest_update.clone();
        standby_agent["agent_id"] = json!("gpu-02");
        standby_agent["protocol_features"][STREAM_FEATURE] = json!(1);
        standby_agent["manifest"]["node"]["id"] = json!("gpu-02");
        standby_agent["manifest"]["node"]["boot_id"] = json!("standby-boot");
        standby_agent["manifest"]["network"]["reachability"][0]["source_node_id"] = json!("gpu-02");
        let first_poll = poll(&standby, standby_agent.clone(), json!([])).await;
        assert_eq!(
            first_poll["manifest_resync_required"], false,
            "{first_poll}"
        );
        standby_agent.as_object_mut().unwrap().remove("manifest");
        confirm_change(share_operation).await;
        let standby_command = || async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let batch = poll(&standby, standby_agent.clone(), json!([])).await;
                    if let Some(command) = batch["commands"]
                        .as_array()
                        .and_then(|commands| commands.first())
                    {
                        return command.clone();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("The approved standby serves a failed route.")
        };
        let unavailable = json!({"failure":"connection_unavailable"});
        let buffered = read(1, page.clone());
        let failed = next_command().await;
        poll(
            &attached,
            agent.clone(),
            json!([{"id":failed["id"],"error":null,"result":unavailable}]),
        )
        .await;
        let backup = standby_command().await;
        assert_eq!(backup["params"], failed["params"]);
        let denial = json!({
            "status":403,"content_type":"text/plain","location":null,"body_b64":"","truncated":false
        });
        poll(
            &standby,
            standby_agent.clone(),
            json!([{"id":backup["id"],"error":null,"result":denial}]),
        )
        .await;
        assert_eq!(buffered.await.unwrap().unwrap().unwrap().status, 403);

        let buffered = read(1, page.clone());
        let refused = next_command().await;
        poll(
            &attached,
            agent.clone(),
            json!([{"id":refused["id"],"error":null,"result":denial}]),
        )
        .await;
        assert_eq!(buffered.await.unwrap().unwrap().unwrap().status, 403);
        assert_eq!(
            poll(&standby, standby_agent.clone(), json!([])).await["commands"],
            json!([])
        );

        let streaming = tokio::spawn(request_stream(address, target));
        let failed = next_command().await;
        assert_eq!(failed["type"], STREAM_COMMAND);
        poll(
            &attached,
            agent.clone(),
            json!([{"id":failed["id"],"error":null,"result":unavailable}]),
        )
        .await;
        let backup = standby_command().await;
        let upload_path = format!(
            "/api/desktop/workspace-stream/{}",
            backup["id"].as_str().unwrap()
        );
        let payload = b"standby bytes";
        let head = PublicPageHead {
            status: 200,
            content_type: "application/octet-stream".into(),
            location: None,
            content_length: Some(payload.len() as u64),
        };
        let mut encoded = head.encode().unwrap();
        encoded.extend(payload);
        assert_eq!(
            send_raw(
                address,
                "PUT",
                &upload_path,
                &[("X-Bridge-Secret", "wire-standby")],
                &encoded
            )
            .await
            .0,
            204
        );
        poll(
            &standby,
            standby_agent.clone(),
            json!([{"id":backup["id"],"error":null,"result":{"complete":true}}]),
        )
        .await;
        let received = streaming.await.unwrap().collect().await.unwrap().to_bytes();
        assert_eq!(received.as_ref(), encoded.as_slice());

        let buffered = read(1, page.clone());
        let claimed = next_command().await;
        poll(
            &attached,
            agent.clone(),
            json!([{
                "id":claimed["id"],"error":"result unavailable","result":null
            }]),
        )
        .await;
        assert!(buffered.await.unwrap().unwrap().is_none());
        assert_eq!(
            poll(&standby, standby_agent.clone(), json!([])).await["commands"],
            json!([])
        );

        let buffered = read(1, page.clone());
        let streaming = tokio::spawn(request_stream(address, target));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reply = routes
                    .handle(
                        &Method::GET,
                        "/api/v4/desktop/status",
                        None,
                        &HeaderMap::new(),
                        Bytes::new(),
                        Some(&admin),
                        "queued-web-reads",
                    )
                    .await
                    .unwrap();
                let status: Value =
                    serde_json::from_slice(&reply.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                if status["data"]["pending_commands"] == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Both webpage reads reached the command queue.");
        assert_eq!(
            poll(&standby, standby_agent.clone(), json!([])).await["commands"],
            json!([])
        );

        // The preferred provider stops polling without claiming either request.
        let wait =
            Duration::from_secs_f64(tofu_front_host::desktop_domain::config::connected_window_s());
        let handed_off = tokio::time::timeout(wait + Duration::from_secs(5), async {
            let mut commands = std::collections::BTreeMap::new();
            while commands.len() < 2 {
                let batch = poll(&standby, standby_agent.clone(), json!([])).await;
                for command in batch["commands"].as_array().unwrap() {
                    commands.insert(command["id"].as_str().unwrap().to_owned(), command.clone());
                }
                if commands.len() < 2 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            commands.into_values()
        })
        .await
        .expect(
            "The current standby gets both reads after the preferred provider becomes offline.",
        );
        assert_eq!(
            poll(&attached, agent.clone(), json!([])).await["commands"],
            json!([])
        );

        for command in handed_off {
            if command["type"] == STREAM_COMMAND {
                let upload_path = format!(
                    "/api/desktop/workspace-stream/{}",
                    command["id"].as_str().unwrap()
                );
                assert_eq!(
                    send_raw(
                        address,
                        "PUT",
                        &upload_path,
                        &[("X-Bridge-Secret", "wire-standby")],
                        &encoded
                    )
                    .await
                    .0,
                    204
                );
                poll(
                    &standby,
                    standby_agent.clone(),
                    json!([{"id":command["id"],"error":null,"result":{"complete":true}}]),
                )
                .await;
            } else {
                assert_eq!(command["type"], "egress_http");
                poll(
                    &standby,
                    standby_agent.clone(),
                    json!([{"id":command["id"],"error":null,"result":denial}]),
                )
                .await;
            }
        }
        assert_eq!(buffered.await.unwrap().unwrap().unwrap().status, 403);
        assert_eq!(
            streaming
                .await
                .unwrap()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            encoded.as_slice()
        );

        let buffered = read(1, page.clone());
        let failed = next_command().await;
        confirm_change(revoke_operation).await;
        poll(
            &attached,
            agent.clone(),
            json!([{"id":failed["id"],"error":null,"result":unavailable}]),
        )
        .await;
        assert!(buffered.await.unwrap().unwrap().is_none());
        assert_eq!(
            poll(&standby, standby_agent.clone(), json!([])).await["commands"],
            json!([])
        );
        store.records.lock().unwrap().remove(&standby_record);
        confirm_change(share_operation).await;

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

async fn request_stream(address: std::net::SocketAddr, url: &str) -> hyper::body::Incoming {
    let socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(socket))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = http::Request::post(PEER_PAGE_PATH)
        .header("Host", "localhost")
        .header("Accept", STREAM_MEDIA_TYPE)
        .header("Content-Type", "application/json")
        .header("X-Bridge-Secret", "wire-token")
        .body(http_body_util::Full::new(Bytes::from(
            json!({"node_id":"borrower","url":url}).to_string(),
        )))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], STREAM_MEDIA_TYPE);
    response.into_body()
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn paired_nodes_download_a_public_file_through_the_stream() {
    exercise_download(false, false, false).await;
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn paired_nodes_and_home_can_read_an_exact_named_http_endpoint() {
    exercise_download(true, false, false).await;
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn one_owner_review_shares_a_site_through_a_delegated_node() {
    exercise_download(false, true, false).await;
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn approved_site_adopts_a_later_delegated_provider() {
    exercise_download(false, true, true).await;
}

async fn exercise_download(named: bool, delegated: bool, follows_delegation: bool) {
    use super::tcp_forward::{fixture_change, workspace_command, workspace_placement};
    use super::{send_raw, serve, AuthGate, AuthMode, Config, FrontHost, HashMap, TestValidator};
    use std::process::Stdio;
    use tofu_resource_fabric::workspace_execution::WorkspaceExecReply;
    use tofu_resource_fabric::{
        network::http_service::{address, HttpService, PROTOCOL_MEDIA_TYPE},
        ServiceId,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::process::Command;

    let binary = super::native_workspace::resolve_native_node_binary();
    let directory = new_temp_dir("streamed-public-file");
    let site = "http://assets.example/";
    let public_file = "http://assets.example/data.bin";
    let bytes: Vec<u8> = (0..3 * 1024 * 1024 + 17)
        .map(|offset| (offset % 251) as u8)
        .collect();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let id = ServiceId::parse("files").unwrap();
    let service = HttpService::parse(&id, &format!("{proxy_url}/data.bin")).unwrap();
    let replacement_service =
        HttpService::parse(&id, &format!("{proxy_url}/replacement.bin")).unwrap();
    let url = if named {
        address(&id)
    } else {
        public_file.to_owned()
    };
    let proxy_bytes = bytes.clone();
    let heads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let origin_heads = heads.clone();
    let origin_gets = gets.clone();
    let origin = tokio::spawn(async move {
        let mut downloads = 0;
        loop {
            let (socket, _) = proxy.accept().await.unwrap();
            let mut proxy_io = BufReader::new(socket);
            let mut first = String::new();
            proxy_io.read_line(&mut first).await.unwrap();
            loop {
                let mut header = String::new();
                let n = proxy_io.read_line(&mut header).await.unwrap();
                assert_ne!(n, 0);
                let header_name = header.split(':').next().unwrap().to_ascii_lowercase();
                assert!(!matches!(
                    header_name.as_str(),
                    "x-bridge-secret" | "authorization" | "cookie"
                ));
                if header == "\r\n" {
                    break;
                }
            }
            let head_target = if named { "/data.bin" } else { site };
            if first == format!("HEAD {head_target} HTTP/1.1\r\n")
                || (named && first == "HEAD /replacement.bin HTTP/1.1\r\n")
            {
                origin_heads.fetch_add(1, Ordering::SeqCst);
                proxy_io
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            } else {
                let get_target = if named {
                    "/replacement.bin"
                } else {
                    public_file
                };
                assert_eq!(first, format!("GET {get_target} HTTP/1.1\r\n"));
                origin_gets.fetch_add(1, Ordering::SeqCst);
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    proxy_bytes.len(),
                );
                proxy_io
                    .get_mut()
                    .write_all(headers.as_bytes())
                    .await
                    .unwrap();
                proxy_io.get_mut().write_all(&proxy_bytes).await.unwrap();
                downloads += 1;
                if downloads == 2 + 2 * usize::from(follows_delegation || named) {
                    break;
                }
            }
        }
    });
    let store = Wave7MockStore::new();
    for (node, key) in [
        ("file-provider", "provider-key"),
        ("file-consumer", "consumer-key"),
        ("file-replacement", "replacement-key"),
    ] {
        store.records.lock().unwrap().insert(
            ("desktop.node.v1".into(), format!("1:{node}")),
            (json!({"version":1,"owner":1,"nodeId":node,"state":"active","credentialId":key,"name":node}), 1),
        );
    }
    store.records.lock().unwrap().insert(
        ("desktop.device_policy.v1".into(), "1".into()),
        (json!({
            "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
            "ceilings":{
                "file-provider":{"write":follows_delegation,"exec":follows_delegation,"gui":false,"egress":true,"codex_login":false},
                "file-replacement":{"write":named,"exec":named,"gui":false,"egress":true,"codex_login":false}
            }
        }), 1),
    );
    let principal = |id, scopes: &[&str]| {
        let mut principal = make_principal(1, id, scopes, false);
        principal.tenant_id = None;
        principal
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let home = format!("http://{address}");
    let node_reads = Arc::new(NodeListReads {
        store: store.clone(),
        count: AtomicUsize::new(0),
        config_reads: AtomicUsize::new(0),
    });
    let routes =
        NativeRoutes::with_store(node_reads.clone()).with_data_dir(directory.0.join("data"));
    let _relay = resource_egress::Listener::bind(&directory.0, 1, routes.clone(), |pid| {
        pid == std::process::id()
    })
    .unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: directory.0.clone(),
        index_file: directory.0.join("index.html"),
    })
    .unwrap()
    .with_auth(Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator {
            tokens: HashMap::from([
                ("owner-token".into(), principal("owner", &["admin"])),
                (
                    "route-viewer-token".into(),
                    principal("route-viewer", &["capabilities"]),
                ),
                (
                    "file-provider-token".into(),
                    principal("provider-key", &["agents:bridge"]),
                ),
                (
                    "file-consumer-token".into(),
                    principal("consumer-key", &["agents:bridge"]),
                ),
                (
                    "file-replacement-token".into(),
                    principal("replacement-key", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    )))
    .with_native_routes(routes);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = serve(listener, host, stopped).await;
    });

    let provider_config = directory.0.join("provider.json");
    let provider_root = directory.0.join("workspace");
    let offer = if named {
        service.target().to_owned()
    } else {
        format!("public-site:{site}")
    };
    let mut local_provider = json!({
        "agent_id":"file-provider",
        "attachments":[{"id":"provider-home","label":"Fixture","url":home,
            "state":"active","secret":"file-provider-token"}]
    });
    if !delegated {
        local_provider["resource_fabric"] = json!({"exported_services":[{
            "service_id":"files", "target":offer,
            "protocol":"http", "bridge_kind":"service_relay"
        }]});
    }
    if follows_delegation {
        std::fs::create_dir(&provider_root).unwrap();
        local_provider["share_roots"] =
            json!([{"name":"files","path":provider_root,"filesystem_id":"fixture-files"}]);
    }
    std::fs::write(&provider_config, local_provider.to_string()).unwrap();
    let change_delegation = |action: &'static str| {
        let node_binary = &binary;
        let config = &provider_config;
        async move {
            let output = Command::new(node_binary)
                .args(["config", action, "provider-home", "--json"])
                .env("TOFU_DESKTOP_CONFIG", config)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    };
    if delegated {
        change_delegation("delegate-public-web").await;
    }
    let start_provider = || {
        let log = std::fs::File::create(directory.0.join("provider.log")).unwrap();
        Command::new(&binary)
            .args([
                "--server",
                &home,
                "--bridge-token",
                "file-provider-token",
                "--allow-egress",
            ])
            .args(follows_delegation.then_some("--allow-write"))
            .args(follows_delegation.then_some("--allow-exec"))
            .env("TOFU_DESKTOP_CONFIG", &provider_config)
            .env("http_proxy", &proxy_url)
            .env("no_proxy", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let wait_for_provider = || async {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if store.records.lock().unwrap().contains_key(&(
                    "desktop.resource_manifest.v1".into(),
                    "1:file-provider".into(),
                )) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{}",
                std::fs::read_to_string(directory.0.join("provider.log")).unwrap()
            )
        });
    };
    let mut provider = if follows_delegation {
        None
    } else {
        let provider = start_provider();
        wait_for_provider().await;
        Some(provider)
    };

    let admin = [
        ("Authorization", "Bearer owner-token"),
        ("Content-Type", "application/json"),
    ];
    let reviews = "/api/v4/resources/changes";
    let peer_headers = [
        ("X-Bridge-Secret", "file-consumer-token"),
        ("Content-Type", "application/json"),
        ("Accept", STREAM_MEDIA_TYPE),
    ];
    let peer_request = json!({"node_id":"file-consumer", "url":url}).to_string();
    let protocol_headers = [
        peer_headers[0],
        peer_headers[1],
        ("Accept", PROTOCOL_MEDIA_TYPE),
    ];
    if named {
        let (status, _, protocol) = send_raw(
            address,
            "POST",
            PEER_PAGE_PATH,
            &protocol_headers,
            peer_request.as_bytes(),
        )
        .await;
        assert_eq!((status, protocol), (200, Value::Null));
    }
    if follows_delegation {
        let query = json!({"network":public_file});
        let missing = workspace_placement(&directory.0, query.clone())
            .await
            .unwrap();
        let route = &missing["network"];
        assert_eq!(route["state"], "approval_required");
        assert_eq!(route["reason"], "share_missing");
        let request = &route["review_request"];
        assert_eq!(
            request,
            &json!({"operation":"share_public_page", "endpoint":public_file,
            "follow_delegated_providers":true})
        );
        assert!(!store
            .records
            .lock()
            .unwrap()
            .keys()
            .any(|(namespace, _)| namespace == "resource_fabric.change.v1"));
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            request.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(
            address,
            "POST",
            &confirm,
            &admin,
            br#"{"follow_delegated_providers":true}"#,
        )
        .await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["state"], "applied");
        let unavailable = workspace_placement(&directory.0, query).await.unwrap_err();
        assert_eq!(unavailable.code, "network_unavailable");
        assert!(unavailable.message.contains("approved"));
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("network", public_file)
            .finish();
        let route = format!("/api/v4/resources/network-route?{query}");
        let (status, _, failure) = send_raw(address, "GET", &route, &admin, b"").await;
        assert_eq!(status, 409, "{failure}");
        assert!(failure["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("approved"));

        assert_eq!(heads.load(Ordering::SeqCst), 0);
        assert_eq!(gets.load(Ordering::SeqCst), 0);
        fixture_change(
            address,
            &admin,
            json!({"operation":"revoke_public_page", "endpoint":public_file}),
        )
        .await;
    }
    let mut request = if named {
        let (status, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
        assert_eq!(status, 200, "{catalog}");
        let center = &catalog["data"]["resource_center"];
        assert!(center["network_resources"].is_null());
        assert_eq!(
            center["discovered"]["services"],
            json!([{
                "id":"files", "address":url, "reviewable":true, "providers":[{"node_id":"file-provider","protocol":"http"}]
            }])
        );
        let private_request = json!({"node_id":"file-consumer", "url":service.endpoint()});
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                private_request.to_string().as_bytes()
            )
            .await
            .0,
            400
        );
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                peer_request.as_bytes()
            )
            .await
            .0,
            404
        );
        let wrong_offer = json!({"operation":"share_named_service","service_id":url,
            "offer":{"node_id":"file-provider","protocol":"tcp"}});
        assert_eq!(
            send_raw(
                address,
                "POST",
                reviews,
                &admin,
                wrong_offer.to_string().as_bytes()
            )
            .await
            .0,
            400
        );

        use tofu_resource_fabric::{
            changes::{named_service_offer_digest, ChangeIntent},
            command_services::CommandServices,
            workspace_execution::CommandServiceReviews,
        };
        let plan = workspace_placement(&directory.0, json!({"network": url}))
            .await
            .unwrap();
        let network = &plan["network"];
        assert_eq!(network["state"], "approval_required");
        let offer_digest = named_service_offer_digest(&ChangeIntent::ShareHttpService {
            service_id: id.clone(),
            endpoint: service.endpoint().to_owned(),
            paired_nodes: false,
        })
        .unwrap();
        assert_eq!(
            network["review_request"],
            json!({
                "operation":"share_named_service","service_id":url,"offer_digest":offer_digest
            })
        );
        assert!(!network.to_string().contains(service.endpoint()));
        let route_query = format!(
            "/api/v4/resources/network-route?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("network", &url)
                .finish()
        );
        let (status, _, response) = send_raw(address, "GET", &route_query, &admin, b"").await;
        assert_eq!(status, 200, "{response}");
        assert_eq!(response["data"]["network"], *network);
        assert_eq!(
            response["data"]["evidence"],
            "authorized_resource_placement"
        );
        let (status, _, viewer) = send_raw(
            address,
            "GET",
            &route_query,
            &[("Authorization", "Bearer route-viewer-token")],
            b"",
        )
        .await;
        assert_eq!(status, 200, "{viewer}");
        assert_eq!(viewer["data"]["network"]["state"], "approval_required");
        assert!(viewer["data"]["network"].get("review_request").is_none());
        assert_eq!(
            send_raw(address, "GET", &route_query, &[], b"").await.0,
            401
        );
        assert_eq!(
            send_raw(
                address,
                "GET",
                &format!("{route_query}&network=extra"),
                &admin,
                b""
            )
            .await
            .0,
            400
        );
        let home_data = directory.0.clone();
        let service_address = url.clone();
        let admission = tokio::task::spawn_blocking(move || {
            let mut control = relay_socket::connect(&home_data, Duration::from_secs(5)).unwrap();
            let services =
                CommandServices::from_tool(Some(&json!({"DOWNLOAD_URL":service_address}))).unwrap();
            let Err(error) = relay_socket::request_command_network(&mut control, 1, &services)
            else {
                panic!("The Home returned listener ports for an unapproved named service.");
            };
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<CommandServiceReviews>()
                .unwrap()
                .refusal()
        })
        .await
        .unwrap();
        assert_eq!(admission["service_reviews"], json!([network]));
        let home_data = directory.0.clone();
        let read_id = id.clone();
        let read_review = tokio::task::spawn_blocking(move || {
            let stream = relay_socket::connect(&home_data, Duration::from_secs(5)).unwrap();
            let reply =
                relay_socket::request_http_service_with_review(stream, 1, &read_id).unwrap();
            let PublicWebRead::ApprovalRequired { review } = reply else {
                panic!("Home opened an unapproved named HTTP stream");
            };
            review.advice()
        })
        .await
        .unwrap();
        assert_eq!(read_review, *network);
        assert_eq!(gets.load(Ordering::SeqCst), 0);
        assert!(!store
            .records
            .lock()
            .unwrap()
            .keys()
            .any(|(namespace, _)| namespace == "resource_fabric.change.v1"));

        std::fs::create_dir_all(directory.0.join("data")).unwrap();
        let root = directory.0.join("download-plan");
        std::fs::create_dir(&root).unwrap();
        fixture_change(
            address,
            &admin,
            json!({
                "operation":"register_workspace", "name":"Download plan", "workspace_root":root,
                "workspace_write":true, "workspace_exec":true
            }),
        )
        .await;
        let plan = workspace_placement(
            &directory.0,
            json!({
                "workspace":"Download plan", "execute":true, "services":{"DOWNLOAD_URL":url}
            }),
        )
        .await
        .unwrap();
        assert_eq!(plan["execution"]["state"], "approval_required");
        assert_eq!(plan["execution"]["service_reviews"], json!([network]));
        assert!(plan["execution"].get("run_command").is_none());
        let mut request = network["review_request"].clone();
        request["paired_nodes"] = json!(true);
        request
    } else {
        json!({"operation":"share_public_site","endpoint":site,"paired_nodes":true})
    };
    if follows_delegation {
        request["follow_delegated_providers"] = true.into();
    }
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &admin,
        request.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    if delegated {
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                peer_request.as_bytes()
            )
            .await
            .0,
            404
        );
        assert_eq!(heads.load(Ordering::SeqCst), 0);
    }
    if named {
        let preview = &draft["data"]["preview"];
        assert_eq!(preview["address"], url);
        assert_eq!(preview["intent"]["operation"], "share_http_service");
        assert_eq!(preview["intent"]["endpoint"], service.endpoint());
        assert_eq!(preview["intent"]["paired_nodes"], true);
    }
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let approval = if follows_delegation {
        assert_eq!(
            draft["data"]["preview"]["intent"]["follow_delegated_providers"],
            true
        );
        assert_eq!(
            send_raw(address, "POST", &confirm, &admin, b"{}").await.0,
            400
        );
        br#"{"follow_delegated_providers":true}"#.as_slice()
    } else {
        b"{}".as_slice()
    };
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, approval).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    if delegated {
        assert_eq!(
            heads.load(Ordering::SeqCst),
            usize::from(!follows_delegation)
        );
        let config = std::fs::read_to_string(&provider_config).unwrap();
        assert!(serde_json::from_str::<Value>(&config)
            .unwrap()
            .get("resource_fabric")
            .is_none());
    }
    if follows_delegation {
        let (_, _, snapshot) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
        assert_eq!(
            snapshot["data"]["resource_center"]["delegated_public_web"],
            json!([
                {"target":format!("public-site:{site}"), "paired_nodes":true}
            ])
        );
        let catalog = snapshot["data"]["resource_center"]["network_resources"]
            .as_array()
            .unwrap();
        let shared = catalog
            .iter()
            .find(|resource| resource["address"] == site)
            .unwrap();
        assert_eq!(shared["kind"], "public_site");
        assert_eq!(
            shared["access"],
            json!(["home_web_read", "paired_web_read"])
        );
        assert_eq!(shared["follows_delegation"], true);
        assert!(shared.get("providers").is_none());
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                peer_request.as_bytes()
            )
            .await
            .0,
            404
        );
        let network = json!({"network":public_file});
        assert_eq!(
            workspace_placement(&directory.0, network.clone())
                .await
                .unwrap_err()
                .code,
            "network_unavailable"
        );
        provider = Some(start_provider());
        wait_for_provider().await;
        let advice = workspace_placement(&directory.0, network).await.unwrap();
        assert_eq!(
            advice["network"],
            json!({"mode":"service_relay", "consumer":"home",
            "provider":"file-provider", "target":public_file, "protocol":"http"})
        );
        let pending = "http://pending-assets.example/file";
        let placement = workspace_placement(&directory.0, json!({"network":pending}))
            .await
            .unwrap();
        let home_data = directory.0.clone();
        let reviews = tokio::task::spawn_blocking(move || {
            let pending = PublicPage::parse(pending).unwrap();
            let socket = || relay_socket::connect(&home_data, Duration::from_secs(5)).unwrap();
            let PublicWebRead::ApprovalRequired { review: preview } =
                relay_socket::request_with_review(socket(), 1, &pending).unwrap()
            else {
                panic!("The Home preview must offer the missing page approval");
            };
            let PublicWebRead::ApprovalRequired { review: download } =
                relay_socket::request_public_stream_with_review(socket(), 1, &pending).unwrap()
            else {
                panic!("The Home download must offer the same approval");
            };
            assert_eq!(preview, download);
            preview
        })
        .await
        .unwrap();
        assert_eq!(reviews.advice(), placement["network"]);
        assert_eq!(heads.load(Ordering::SeqCst), 0);
        assert_eq!(gets.load(Ordering::SeqCst), 0);
    }

    let consumer_config = directory.0.join("consumer.json");
    std::fs::write(&consumer_config, json!({
        "agent_id":"file-consumer",
        "attachments":[{"id":"fixture-home","label":"Fixture","url":home,"state":"active","secret":"file-consumer-token"}]
    }).to_string()).unwrap();
    let closed_proxy = tokio::net::TcpSocket::new_v4().unwrap();
    closed_proxy.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let unavailable_proxy = format!("http://{}", closed_proxy.local_addr().unwrap());
    let mut web_forward = if named {
        let spoof = json!({"node_id":"file-provider", "url":url}).to_string();
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &protocol_headers,
                spoof.as_bytes()
            )
            .await
            .0,
            403
        );
        let counts = (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst));
        let forward = start_web_forward(&binary, &consumer_config, &url, &unavailable_proxy).await;
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            counts
        );
        assert_ne!(forward.2, "/");
        assert_eq!(read_forwarded_web(forward.1, "/").await, (404, Vec::new()));
        Some(forward)
    } else {
        None
    };

    let mut replacement = None;
    let scoped_id = ServiceId::parse("files-scoped").unwrap();
    let scoped_service = HttpService::parse(&scoped_id, replacement_service.endpoint()).unwrap();
    let scoped_address = tofu_resource_fabric::network::http_service::address(&scoped_id);
    let replacement_root = directory.0.join("replacement-workspace");
    if named {
        std::fs::create_dir(&replacement_root).unwrap();
        let config = directory.0.join("replacement.json");
        std::fs::write(&config, json!({
            "agent_id":"file-replacement",
            "share_roots":[{"name":"files","path":replacement_root,"filesystem_id":"replacement-files"}],
            "resource_fabric":{"exported_services":[{
                "service_id":id, "target":replacement_service.target(),
                "protocol":"http", "bridge_kind":"service_relay"
            }, {
                "service_id":scoped_id, "target":scoped_service.target(),
                "protocol":"http", "bridge_kind":"service_relay"
            }]}
        }).to_string()).unwrap();
        replacement = Some(
            Command::new(&binary)
                .args([
                    "--server",
                    &home,
                    "--bridge-token",
                    "file-replacement-token",
                    "--allow-egress",
                    "--allow-write",
                    "--allow-exec",
                ])
                .env("TOFU_DESKTOP_CONFIG", &config)
                .env("no_proxy", "127.0.0.1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if store.records.lock().unwrap().contains_key(&(
                    "desktop.resource_manifest.v1".into(),
                    "1:file-replacement".into(),
                )) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let selection = json!({"operation":"move_service","service_id":url,"destination_node":"file-replacement"});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            selection.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        assert_eq!(
            draft["data"]["preview"]["intent"]["endpoint"],
            replacement_service.endpoint()
        );
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["state"], "applied");
    }

    let named_inputs =
        json!({"workspace":"Replacement downloads", "services":{"DOWNLOAD_URL":url}});
    if named {
        fixture_change(address, &admin, json!({
            "operation":"register_workspace","name":"Replacement downloads","workspace_root":replacement_root,
            "workspace_write":true,"workspace_exec":true,
            "native":{"node_id":"file-replacement","root_id":"file-replacement.files","filesystem_id":"replacement-files"}
        })).await;
        let mut plan_input = named_inputs.clone();
        plan_input["execute"] = true.into();
        let plan = workspace_placement(&directory.0, plan_input).await.unwrap();
        assert_eq!(plan["execution"]["node"], "file-replacement");
        assert_eq!(
            plan["execution"]["run_command"]["services"],
            named_inputs["services"]
        );
        let advice = workspace_placement(
            &directory.0,
            json!({
                "workspace":"Replacement downloads", "network":url,
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            advice["network"],
            json!({"mode":"service_relay", "consumer":"file-replacement",
            "provider":"file-replacement", "target":url, "protocol":"http"})
        );
        assert!(!advice.to_string().contains(&proxy_url));
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("network", &url)
            .append_pair("workspace", "Replacement downloads")
            .finish();
        let request = format!("/api/v4/resources/network-route?{query}");
        let (status, headers, checked) = send_raw(address, "GET", &request, &admin, b"").await;
        assert_eq!(status, 200, "{checked}");
        assert_eq!(checked["data"]["network"], advice["network"]);
        assert_eq!(
            headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        assert_eq!(gets.load(Ordering::SeqCst), 0);
        assert_eq!(gets.load(Ordering::SeqCst), 0);
        fixture_change(
            address,
            &admin,
            json!({
                "operation":"share_named_service", "service_id":scoped_address
            }),
        )
        .await;
        let scoped_inputs = json!({
            "workspace":"Replacement downloads", "services":{"DOWNLOAD_URL":scoped_address}
        });
        let mut scoped_plan = scoped_inputs.clone();
        scoped_plan["execute"] = true.into();
        let pending = workspace_placement(&directory.0, scoped_plan)
            .await
            .unwrap();
        let review = &pending["execution"]["service_reviews"][0];
        assert_eq!(review["consumer"], "file-replacement");
        assert_eq!(
            review["review_request"]["operation"],
            "extend_named_service_access"
        );
        assert!(!review.to_string().contains(scoped_service.endpoint()));
        let draft = fixture_change(address, &admin, review["review_request"].clone()).await;
        assert_eq!(
            draft["data"]["preview"]["intent"]["endpoint"],
            scoped_service.endpoint()
        );
        let other_peer = json!({"node_id":"file-consumer", "url":scoped_address}).to_string();
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                other_peer.as_bytes()
            )
            .await
            .0,
            404
        );
        let mut batch = scoped_inputs.clone();
        batch["services"]["REFERENCE_URL"] = json!(url);
        let mut plan_input = batch.clone();
        plan_input["execute"] = true.into();
        let traffic = (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst));
        let before = node_reads.config_reads.load(Ordering::SeqCst);
        let plan = workspace_placement(&directory.0, plan_input.clone())
            .await
            .unwrap();
        assert_eq!(node_reads.config_reads.load(Ordering::SeqCst) - before, 1);
        assert_eq!(
            plan["execution"]["run_command"]["services"],
            batch["services"]
        );
        let webpage = "https://downloads.example/docs";
        plan_input["services"]["PUBLIC_URL"] = json!(webpage);
        let before = node_reads.config_reads.load(Ordering::SeqCst);
        let pending = workspace_placement(&directory.0, plan_input).await.unwrap();
        assert_eq!(node_reads.config_reads.load(Ordering::SeqCst) - before, 1);
        let reviews = pending["execution"]["service_reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["target"], webpage);
        assert!(pending["execution"].get("run_command").is_none());
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            traffic
        );
        assert_eq!(gets.load(Ordering::SeqCst), 0);
        let result = workspace_command(&directory.0, &batch, r#"
            test -n "$REFERENCE_URL" || exit 3
            if curl --noproxy '*' --fail --silent -o ignored.bin "${DOWNLOAD_URL}/other"; then exit 2; fi
            curl --noproxy '*' --fail --silent --show-error -o shared.bin "$DOWNLOAD_URL" &&
                printf '%s' "$DOWNLOAD_URL"
        "#).await;
        let WorkspaceExecReply::Finished { node, output, .. } = result else {
            panic!("Could not read the named file on the replacement node: {result:?}");
        };
        assert_eq!(node.as_str(), "file-replacement");
        assert_eq!(output.exit_code, Some(0), "{output:?}");
        assert_eq!(
            std::fs::read(replacement_root.join("shared.bin")).unwrap(),
            bytes
        );
        let local = output
            .stdout
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        assert!(tokio::net::TcpStream::connect(local).await.is_err());
    }

    let output = Command::new(&binary)
        .args(["fetch", &url])
        .env("TOFU_DESKTOP_CONFIG", &consumer_config)
        .env("http_proxy", &unavailable_proxy)
        .env("no_proxy", "127.0.0.1")
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, bytes);
    if follows_delegation {
        web_forward =
            Some(start_web_forward(&binary, &consumer_config, site, &unavailable_proxy).await);
    }
    if let Some((_, loopback, path)) = &web_forward {
        let path = if named { path } else { "/data.bin" };
        let (status, body) = read_forwarded_web(*loopback, path).await;
        assert_eq!(status, 200);
        assert_eq!(body, bytes);
    }
    let home_data = directory.0.clone();
    let (length, from_home) = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        if follows_delegation {
            let check = relay_socket::connect(&home_data, Duration::from_secs(20)).unwrap();
            relay_socket::check_command_web(check, 1, &[public_file].into()).unwrap();
        }
        let stream = relay_socket::connect(&home_data, Duration::from_secs(20)).unwrap();
        let (head, mut body) = if named {
            let id = ServiceId::parse("files").unwrap();
            let services =
                tofu_resource_fabric::command_services::CommandServices::from_tool(Some(
                    &json!({"FILE_URL":tofu_resource_fabric::network::http_service::address(&id)}),
                ))
                .unwrap();
            let mut control = relay_socket::connect(&home_data, Duration::from_secs(20)).unwrap();
            let ports = relay_socket::request_command_network(&mut control, 1, &services).unwrap();
            assert!(ports.http.contains(&id));
            assert!(ports.tcp.is_empty());
            relay_socket::request_http_service(stream, 1, &id)
        } else {
            let page = PublicPage::parse(public_file).unwrap();
            relay_socket::request_public_stream(stream, 1, &page)
        }
        .unwrap()
        .unwrap();
        assert_eq!(head.status, 200);
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        (head.content_length, bytes)
    })
    .await
    .unwrap();
    assert_eq!(length, Some(bytes.len() as u64));
    assert_eq!(from_home, bytes);
    let inputs = json!({"workspace":"Resource downloads", "services":{"DOWNLOAD_URL":public_file}});
    if follows_delegation {
        let (_, _, snapshot) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
        assert_eq!(snapshot["data"]["rev"], receipt["data"]["revision"]);
        fixture_change(address, &admin, json!({
            "operation":"register_workspace","name":"Resource downloads","workspace_root":provider_root,
            "workspace_write":true,"workspace_exec":true,
            "native":{"node_id":"file-provider","root_id":"file-provider.files","filesystem_id":"fixture-files"}
        })).await;
        let home_only = "https://home-only.example/docs";
        let request = json!({"operation":"share_public_page", "endpoint":home_only, "follow_delegated_providers":true});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            request.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        assert_eq!(
            send_raw(
                address,
                "POST",
                &confirm,
                &admin,
                br#"{"follow_delegated_providers":true}"#
            )
            .await
            .0,
            200
        );
        let preview = workspace_placement(
            &directory.0,
            json!({
                "network":home_only, "workspace":"Resource downloads", "execute":true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(preview["network"]["reason"], "paired_audience_missing");
        let audience_request = json!({"operation":"set_public_web_audience",
            "endpoint":home_only, "scope":"page", "paired_nodes":true});
        assert_eq!(preview["network"]["review_request"], audience_request);
        assert!(preview["execution"].get("run_command").is_none());
        let other_page = "https://home-only.example/assets";
        let another_shared_page = format!("{site}another.bin");
        let dependencies = json!({"workspace":"Resource downloads", "execute":true,
            "services":{"FILE_URL":home_only, "COPY_URL":home_only, "OTHER_URL":other_page,
                "DOWNLOAD_URL":public_file, "ANOTHER_URL":another_shared_page}});
        let before = node_reads.count.load(Ordering::SeqCst);
        let origin_reads = (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst));
        let preview = workspace_placement(&directory.0, dependencies.clone())
            .await
            .unwrap();
        assert_eq!(node_reads.count.load(Ordering::SeqCst) - before, 1);
        assert_eq!(preview["execution"]["state"], "approval_required");
        assert!(preview["execution"].get("run_command").is_none());
        let routes = preview["execution"]["service_reviews"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["target"], other_page);
        assert_eq!(routes[0]["reason"], "share_missing");
        assert_eq!(routes[1]["target"], home_only);
        assert_eq!(routes[1]["reason"], "paired_audience_missing");
        assert_eq!(routes[1]["review_request"], audience_request);
        assert!(routes
            .iter()
            .all(|route| route["review_request"]["paired_nodes"] == true));

        std::fs::create_dir_all(directory.0.join("data")).unwrap();
        let home_root = directory.0.join("home-downloads");
        std::fs::create_dir(&home_root).unwrap();
        fixture_change(
            address,
            &admin,
            json!({
                "operation":"register_workspace","name":"Home downloads","workspace_root":home_root,
                "workspace_write":true,"workspace_exec":true
            }),
        )
        .await;
        let before = node_reads.count.load(Ordering::SeqCst);
        let alternative = workspace_placement(
            &directory.0,
            json!({
                "workspace_candidates":["Resource downloads","Home downloads"], "execute":true,
                "services":{"HOME_URL":home_only,"DOWNLOAD_URL":public_file}
            }),
        )
        .await
        .unwrap();
        assert_eq!(node_reads.count.load(Ordering::SeqCst) - before, 1);
        assert_eq!(alternative["execution"]["node"], "home");
        assert_eq!(
            alternative["execution"]["run_command"]["services"]["HOME_URL"],
            home_only
        );

        let refused =
            workspace_command(&directory.0, &dependencies, "touch unexpected-execution").await;
        let WorkspaceExecReply::Refused {
            approval: None,
            service_reviews,
            ..
        } = refused
        else {
            panic!("The command should ask for the same page reviews as placement.");
        };
        assert_eq!(
            service_reviews
                .iter()
                .map(|review| review.advice())
                .collect::<Vec<_>>(),
            *routes
        );
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            origin_reads
        );
        assert!(!provider_root.join("unexpected-execution").exists());
        let combined = json!({"operation":"approve_command_access",
            "review_origin":{"conversation_id":"downloads","turn_id":"requirements","round":0},
            "changes":[routes[0]["review_request"], routes[1]["review_request"]]});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            combined.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        assert_eq!(
            draft["data"]["preview"]["intent"]["changes"][1]["preview"]["intent"],
            audience_request
        );
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(
            address,
            "POST",
            &confirm,
            &admin,
            br#"{"follow_delegated_providers":true}"#,
        )
        .await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["state"], "applied");
        assert_eq!(
            receipt["data"]["revision"].as_i64(),
            draft["data"]["base_revision"].as_i64().map(|rev| rev + 1)
        );
        let plan = workspace_placement(&directory.0, dependencies)
            .await
            .unwrap();
        assert!(plan["execution"]["run_command"].is_object());
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            origin_reads
        );
        fixture_change(
            address,
            &admin,
            json!({"operation":"revoke_public_page", "endpoint":home_only}),
        )
        .await;
        fixture_change(
            address,
            &admin,
            json!({"operation":"revoke_public_page", "endpoint":other_page}),
        )
        .await;
        let mut plan_input = inputs.clone();
        plan_input["services"]["ANOTHER_URL"] = json!(another_shared_page);
        plan_input["execute"] = true.into();
        let plan = workspace_placement(&directory.0, plan_input.clone())
            .await
            .unwrap();
        assert_eq!(plan["execution"]["node"], "file-provider");
        assert_eq!(
            plan["execution"]["run_command"]["services"],
            plan_input["services"]
        );
        fixture_change(
            address,
            &admin,
            json!({"operation":"set_public_web_audience",
            "scope":"site", "endpoint":site, "paired_nodes":false}),
        )
        .await;
        plan_input["services"]["OTHER_URL"] = json!(other_page);
        let pending_site = workspace_placement(&directory.0, plan_input.clone())
            .await
            .unwrap();
        let pending_reviews = pending_site["execution"]["service_reviews"]
            .as_array()
            .unwrap();
        assert_eq!(pending_reviews.len(), 2);
        let choice = pending_reviews
            .iter()
            .find(|item| item["reason"] == "site_access_choice_required")
            .unwrap();
        let other_review = pending_reviews
            .iter()
            .find(|item| item["target"] == other_page)
            .unwrap();
        assert_eq!(choice["reason"], "site_access_choice_required");
        assert_eq!(choice["target"], site);
        assert_eq!(choice["consumer"], "file-provider");
        let page_requests = choice["review_choices"]["pages"].as_array().unwrap();
        assert_eq!(page_requests.len(), 2);
        for endpoint in [public_file, another_shared_page.as_str()] {
            assert!(page_requests.iter().any(|request| request == &json!({
                "operation":"share_public_page_from_site", "endpoint":endpoint, "follow_delegated_providers":true,
            })));
        }
        let site_request = &choice["review_choices"]["site"];
        assert_eq!(
            site_request,
            &json!({
                "operation":"set_public_web_audience", "scope":"site", "endpoint":site, "paired_nodes":true,
            })
        );
        assert!(pending_site["execution"].get("run_command").is_none());
        let refused =
            workspace_command(&directory.0, &plan_input, "touch unapproved-site-ran").await;
        let WorkspaceExecReply::Refused {
            approval: None,
            service_reviews,
            ..
        } = refused
        else {
            panic!("The command entered before the owner chose a scope.");
        };
        let refusal =
            tofu_resource_fabric::workspace_execution::CommandServiceReviews(service_reviews)
                .refusal();
        assert_eq!(
            refusal["service_reviews"].as_array().unwrap(),
            pending_reviews
        );
        assert!(!provider_root.join("unapproved-site-ran").exists());

        let ready_site = json!({"operation":"approve_command_access","changes":[
            site_request, other_review["review_request"],
        ]});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            ready_site.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        assert_eq!(
            draft["data"]["preview"]["intent"]["changes"][0]["preview"]["intent"],
            *site_request
        );
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, approval).await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(
            receipt["data"]["revision"].as_i64(),
            draft["data"]["base_revision"].as_i64().map(|rev| rev + 1)
        );
        let now_runnable = workspace_placement(&directory.0, plan_input).await.unwrap();
        assert!(now_runnable["execution"]["run_command"].is_object());
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            origin_reads
        );
        fixture_change(
            address,
            &admin,
            json!({"operation":"revoke_public_page", "endpoint":other_page}),
        )
        .await;
        fixture_change(
            address,
            &admin,
            json!({"operation":"set_public_web_audience",
            "scope":"site", "endpoint":site, "paired_nodes":false}),
        )
        .await;
        let mut exact_input = inputs.clone();
        exact_input["execute"] = true.into();
        let exact_plan = workspace_placement(&directory.0, exact_input.clone())
            .await
            .unwrap();
        let request = &exact_plan["execution"]["service_reviews"][0]["review_request"];
        assert_eq!(
            request,
            &json!({"operation":"share_public_page_from_site", "endpoint":public_file,
            "follow_delegated_providers":true})
        );
        assert!(exact_plan["execution"].get("run_command").is_none());
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            request.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        assert_eq!(draft["data"]["preview"]["site"], site);
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        assert_eq!(
            send_raw(address, "POST", &confirm, &admin, b"{}").await.0,
            400
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, approval).await;
        assert_eq!(status, 200, "{receipt}");
        let mut sibling = exact_input.clone();
        sibling["services"]["DOWNLOAD_URL"] = json!(another_shared_page);
        let pending = workspace_placement(&directory.0, sibling).await.unwrap();
        assert_eq!(
            pending["execution"]["service_reviews"][0]["target"],
            another_shared_page
        );
        assert!(pending["execution"].get("run_command").is_none());
        let exact_plan = workspace_placement(&directory.0, exact_input)
            .await
            .unwrap();
        assert_eq!(
            (heads.load(Ordering::SeqCst), gets.load(Ordering::SeqCst)),
            origin_reads
        );
        let result = workspace_command(&directory.0, &exact_plan["execution"]["run_command"],
            r#"curl --noproxy '*' --fail --silent --show-error -o shared.bin "$DOWNLOAD_URL" && printf '%s' "$DOWNLOAD_URL""#).await;
        let WorkspaceExecReply::Finished { node, output, .. } = result else {
            panic!("Could not read the shared file in its serving workspace: {result:?}");
        };
        assert_eq!(node.as_str(), "file-provider");
        assert_eq!(output.exit_code, Some(0), "{output:?}");
        assert_eq!(
            std::fs::read(provider_root.join("shared.bin")).unwrap(),
            bytes
        );
        let port = output
            .stdout
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        assert!(tokio::net::TcpStream::connect(port).await.is_err());
        fixture_change(
            address,
            &admin,
            json!({"operation":"revoke_public_page", "endpoint":public_file}),
        )
        .await;
        let catalog = snapshot["data"]["resource_center"]["network_resources"]
            .as_array()
            .unwrap();
        let shared = catalog
            .iter()
            .find(|resource| resource["address"] == site)
            .unwrap();
        let candidates = shared["providers"].as_array().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["node_id"], "file-provider");
        assert_eq!(candidates[0]["online"], true);
        let routes = snapshot["data"]["resource_center"]["network_exports"]
            .as_array()
            .unwrap();
        assert!(routes.iter().any(|route| {
            route["target"] == format!("public-site:{site}")
                && route["provider_node_id"] == "file-provider"
                && route["authorized"] == true
        }));
    }
    if delegated {
        change_delegation("revoke-public-web").await;
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                peer_request.as_bytes()
            )
            .await
            .0,
            404
        );
    }
    if named {
        let revoke = json!({"operation":"revoke_http_service","service_id":id});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            revoke.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["state"], "applied");
        assert_eq!(
            send_raw(
                address,
                "POST",
                PEER_PAGE_PATH,
                &peer_headers,
                peer_request.as_bytes()
            )
            .await
            .0,
            404
        );
        let (mut child, loopback, path) = web_forward.take().unwrap();
        assert_eq!(read_forwarded_web(loopback, &path).await, (404, Vec::new()));
        child.kill().await.unwrap();
        let mut revoked_input = named_inputs.clone();
        revoked_input["execute"] = true.into();
        let revoked = workspace_placement(&directory.0, revoked_input)
            .await
            .unwrap();
        let reviews = revoked["execution"]["service_reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0]["target"], url);
        assert_eq!(reviews[0]["consumer"], "file-replacement");
        assert!(revoked["execution"].get("run_command").is_none());
        let refused =
            workspace_command(&directory.0, &named_inputs, "touch unexpected-execution").await;
        assert!(
            matches!(&refused, WorkspaceExecReply::Refused { approval: None, service_reviews, .. }
            if service_reviews.len() == 1 && service_reviews[0].advice() == reviews[0]),
            "{refused:?}"
        );
        assert!(!replacement_root.join("unexpected-execution").exists());
    }
    if follows_delegation {
        let revoke = json!({"operation":"revoke_public_site","endpoint":site});
        let (status, _, draft) = send_raw(
            address,
            "POST",
            reviews,
            &admin,
            revoke.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let confirm = format!(
            "{reviews}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
        assert_eq!(status, 200, "{receipt}");
        let (_, _, snapshot) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
        assert!(snapshot["data"]["resource_center"]
            .get("delegated_public_web")
            .is_none());
        let revoked = workspace_placement(
            &directory.0,
            json!({
                "workspace":"Resource downloads", "network":public_file,
            }),
        )
        .await
        .unwrap();
        assert_eq!(revoked["network"]["reason"], "share_missing");
        let refused = workspace_command(&directory.0, &inputs, "touch unexpected-execution").await;
        assert!(
            matches!(refused, WorkspaceExecReply::Refused { approval: None, service_reviews, .. }
            if service_reviews.len() == 1 && service_reviews[0].advice() == revoked["network"])
        );
        assert!(!provider_root.join("unexpected-execution").exists());
        let (mut child, loopback, _) = web_forward.take().unwrap();
        let (status, body) = read_forwarded_web(loopback, "/data.bin").await;
        assert_eq!(status, 404);
        assert!(body.is_empty());
        child.kill().await.unwrap();
    }
    origin.await.unwrap();
    provider.unwrap().kill().await.unwrap();
    if let Some(mut replacement) = replacement {
        replacement.kill().await.unwrap();
    }
    stop.send(()).unwrap();
    server.await.unwrap();
}

async fn start_web_forward(
    binary: &std::ffi::OsStr,
    config: &std::path::Path,
    target: &str,
    proxy: &str,
) -> (tokio::process::Child, std::net::SocketAddr, String) {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new(binary)
        .args(["forward", target])
        .env("TOFU_DESKTOP_CONFIG", config)
        .env("http_proxy", proxy)
        .env("no_proxy", "127.0.0.1")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut url = String::new();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    tokio::time::timeout(Duration::from_secs(5), output.read_line(&mut url))
        .await
        .unwrap()
        .unwrap();
    let (authority, path) = url
        .trim()
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let loopback: std::net::SocketAddr = authority.parse().unwrap();
    assert!(loopback.ip().is_loopback());
    (child, loopback, format!("/{path}"))
}

async fn read_forwarded_web(loopback: std::net::SocketAddr, path: &str) -> (u16, Vec<u8>) {
    use http_body_util::{BodyExt, Empty};
    let socket = tokio::net::TcpStream::connect(loopback).await.unwrap();
    let (mut client, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(socket))
            .await
            .unwrap();
    let connection = tokio::spawn(connection);
    let request = http::Request::get(path)
        .header(http::header::HOST, loopback.to_string())
        .header(http::header::AUTHORIZATION, "Bearer loopback-only")
        .header(http::header::COOKIE, "local=value")
        .body(Empty::<bytes::Bytes>::new())
        .unwrap();
    let response = client.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    connection.await.unwrap().unwrap();
    (status, bytes)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn web_audience_review_reuses_an_offline_provider_and_fences_old_reviews() {
    use super::resource_change_request;
    use tofu_resource_fabric::{changes, registered::CONFIG_NAMESPACE, NodeId};

    const REVIEWS: &str = "/api/v4/resources/changes";
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store.clone());
    let mut admin = make_principal(1, "owner", &["admin"], false);
    admin.tenant_id = None;
    let home = NodeId::parse("home").unwrap();
    let provider = NodeId::parse("offline").unwrap();
    let url = "https://pages.example/";
    let site = PublicWebShare::parse(url, PublicWebScope::Site).unwrap();
    let page = PublicWebShare::parse(url, PublicWebScope::Page).unwrap();
    let config =
        changes::share_public_web(Map::new(), &site, &home, [provider.clone()], false).unwrap();
    let config = changes::share_public_web(config, &page, &home, [provider], false).unwrap();
    let key = (CONFIG_NAMESPACE.into(), "1".into());
    store.records.lock().unwrap().extend([
        (key.clone(), (Value::Object(config.clone()), 1)),
        (("desktop.node.v1".into(), "1:offline".into()), (json!({
            "version":1, "owner":1, "nodeId":"offline", "name":"Offline", "credentialId":"offline-key", "state":"active",
        }), 1)),
    ]);
    let request = |paired_nodes| {
        json!({"operation":"set_public_web_audience", "scope":"site",
        "endpoint":"https://pages.example/an/article", "paired_nodes":paired_nodes})
    };
    let (status, draft) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request(true)).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["data"]["preview"]["intent"]["endpoint"], url);
    assert_eq!(draft["data"]["preview"]["intent"]["paired_nodes"], true);
    assert_eq!(store.records.lock().unwrap()[&key].1, 1);
    let (_, stale) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request(false)).await;
    let confirm = |draft: &Value| {
        format!(
            "{REVIEWS}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        )
    };
    let (status, receipt) =
        resource_change_request(&routes, Method::POST, &confirm(&draft), &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");
    let mut expected = Value::Object(config.clone());
    expected["network_exports"][0]
        .as_object_mut()
        .unwrap()
        .remove("allowed_consumers");
    {
        let records = store.records.lock().unwrap();
        assert_eq!(records[&key].1, 2);
        assert_eq!(
            records[&key].0["network_exports"],
            expected["network_exports"]
        );
    }
    let (_, receipt) =
        resource_change_request(&routes, Method::POST, &confirm(&stale), &admin, json!({})).await;
    assert_eq!(receipt["data"]["state"], "revision_changed");
    let (_, current) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request(false)).await;
    let (_, receipt) =
        resource_change_request(&routes, Method::POST, &confirm(&current), &admin, json!({})).await;
    assert_eq!(receipt["data"]["state"], "applied");
    let records = store.records.lock().unwrap();
    assert_eq!(records[&key].1, 3);
    assert_eq!(
        records[&key].0["network_exports"],
        config["network_exports"]
    );
}

#[tokio::test]
async fn tool_round_reopens_the_same_record_and_refreshes_stale_reviews_explicitly() {
    use super::resource_change_request;
    use tofu_resource_fabric::{changes::NAMESPACE, registered::CONFIG_NAMESPACE};

    const REVIEWS: &str = "/api/v4/resources/changes";
    let store = Wave7MockStore::new();
    let routes = NativeRoutes::with_store(store.clone());
    let mut admin = make_principal(1, "admin", &["admin"], false);
    admin.tenant_id = None;
    let request = json!({
        "operation": "approve_command_access",
        "review_origin": {"conversation_id":"reports", "turn_id":"assistant-test", "round":4},
        "changes": [
            {"operation":"share_public_page", "endpoint":"https://example.test/one", "follow_delegated_providers":true},
            {"operation":"share_public_page", "endpoint":"https://example.test/two", "follow_delegated_providers":true}
        ]
    });
    let (left, right) = tokio::join!(
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request.clone()),
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request.clone()),
    );
    assert!(matches!(
        (left.0, right.0),
        (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
    ));
    assert_eq!(left.1["data"], right.1["data"]);
    let first = left.1["data"]["id"].as_str().unwrap();
    let first_confirm = format!("{REVIEWS}/{first}/confirm");
    let draft_count = || {
        store
            .records
            .lock()
            .unwrap()
            .keys()
            .filter(|(namespace, _)| namespace == NAMESPACE)
            .count()
    };
    assert_eq!(draft_count(), 1);

    // Advance the configuration while the original review is still open.
    let (_, ordinary) = resource_change_request(&routes, Method::POST, REVIEWS, &admin, json!({
        "operation":"register_service", "name":"Metrics", "endpoint":"https://metrics.example.test/api"
    })).await;
    let ordinary_confirm = format!(
        "{REVIEWS}/{}/confirm",
        ordinary["data"]["id"].as_str().unwrap()
    );
    assert_eq!(
        resource_change_request(&routes, Method::POST, &ordinary_confirm, &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    let approve = json!({"follow_delegated_providers":true});
    let (_, stale) = resource_change_request(
        &routes,
        Method::POST,
        &first_confirm,
        &admin,
        approve.clone(),
    )
    .await;
    assert_eq!(stale["data"]["state"], "revision_changed");
    let (_, reopened) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, request.clone()).await;
    assert_eq!(reopened["data"], stale["data"]);
    assert_eq!(draft_count(), 2);

    let mut different = request.clone();
    different["changes"][0]["endpoint"] = json!("https://example.test/another");
    different["replace_review"] = json!(first);
    assert_eq!(
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, different.clone())
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    different.as_object_mut().unwrap().remove("replace_review");
    let (status, separate) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, different).await;
    assert_eq!(status, StatusCode::CREATED, "{separate}");
    assert_ne!(separate["data"]["id"], first);

    let mut replace = request.clone();
    replace["replace_review"] = json!(first);
    let (status, draft) =
        resource_change_request(&routes, Method::POST, REVIEWS, &admin, replace.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let next = draft["data"]["id"].as_str().unwrap();
    assert_ne!(first, next);
    assert_eq!(draft["data"]["base_revision"], 1);
    let (_, original) = resource_change_request(
        &routes,
        Method::POST,
        &first_confirm,
        &admin,
        approve.clone(),
    )
    .await;
    assert_eq!(original["data"]["state"], "revision_changed");
    let confirm = format!("{REVIEWS}/{next}/confirm");
    store.lose_resource_receipt.store(true, Ordering::SeqCst);
    let (status, _) =
        resource_change_request(&routes, Method::POST, &confirm, &admin, approve).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let restarted = NativeRoutes::with_store(store.clone());
    let (_, pending) =
        resource_change_request(&restarted, Method::POST, REVIEWS, &admin, request.clone()).await;
    assert_eq!(pending["data"]["id"], next);
    assert_eq!(pending["data"]["state"], "applying");
    let (status, applied) =
        resource_change_request(&restarted, Method::POST, &confirm, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["state"], "applied");
    assert_eq!(applied["data"]["revision"], 2);

    for body in [request, replace] {
        let (status, receipt) =
            resource_change_request(&restarted, Method::POST, REVIEWS, &admin, body).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["data"], applied["data"]);
    }
    assert_eq!(draft_count(), 4);
    assert_eq!(
        store.records.lock().unwrap()[&(CONFIG_NAMESPACE.into(), "1".into())].1,
        2
    );
}

/// Hermetic non-ignored protocol test exercising the named HTTP service
/// discovery, review/confirm, `Accept: PROTOCOL_MEDIA_TYPE` + `STREAM_MEDIA_TYPE`
/// streaming over `/api/desktop/public-page` + `/api/desktop/workspace-stream/{id}`,
/// and immediate revocation using an in-process mock paired provider node.
#[tokio::test]
async fn hermetic_mock_node_streams_named_http_endpoint_and_revokes_cleanly() {
    use super::{send_raw, serve, AuthGate, AuthMode, Config, FrontHost, HashMap, TestValidator};
    use std::sync::atomic::AtomicBool;
    use tofu_resource_fabric::{
        network::{
            http_service::{address as http_address, HttpService, FEATURE, PROTOCOL_MEDIA_TYPE},
            public_page::PublicPageHead,
        },
        ServiceId,
    };
    use tokio::net::TcpListener;

    let directory = new_temp_dir("hermetic-http-stream");
    let id = ServiceId::parse("files").unwrap();
    let endpoint = "http://127.0.0.1:18080/data.bin";
    let service = HttpService::parse(&id, endpoint).unwrap();
    let logical_url = http_address(&id);

    let store = Wave7MockStore::new();
    for (node, key) in [
        ("file-provider", "provider-key"),
        ("file-consumer", "consumer-key"),
    ] {
        store.records.lock().unwrap().insert(
            ("desktop.node.v1".into(), format!("1:{node}")),
            (
                json!({"version":1,"owner":1,"nodeId":node,"state":"active","credentialId":key,"name":node}),
                1,
            ),
        );
    }
    store.records.lock().unwrap().insert(
        ("desktop.device_policy.v1".into(), "1".into()),
        (
            json!({
                "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
                "ceilings":{
                    "file-provider":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false}
                }
            }),
            1,
        ),
    );
    let principal = |key_id, scopes: &[&str]| {
        let mut p = make_principal(1, key_id, scopes, false);
        p.tenant_id = None;
        p
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(directory.0.join("data"));
    let host = FrontHost::new(Config {
        listen: address,
        static_root: directory.0.clone(),
        index_file: directory.0.join("index.html"),
    })
    .unwrap()
    .with_auth(Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator {
            tokens: HashMap::from([
                ("owner-token".into(), principal("owner", &["admin"])),
                (
                    "provider-token".into(),
                    principal("provider-key", &["agents:bridge"]),
                ),
                (
                    "consumer-token".into(),
                    principal("consumer-key", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    )))
    .with_native_routes(routes);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = serve(listener, host, stopped).await;
    });

    // 1. Mock provider publishes its named HTTP service offer via `/api/desktop/poll`.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let provider_headers = [
        ("X-Bridge-Secret", "provider-token"),
        ("Content-Type", "application/json"),
    ];
    let provider_agent = json!({
        "agent_id": "file-provider",
        "protocol_version": 3,
        "execution_slots": 0,
        "active_command_ids": [],
        "protocol_features": {
            "resource_manifest": 1,
            (PublicWebScope::Page.feature()): 1,
            (FEATURE): 1,
            (STREAM_FEATURE): 1,
        },
        "capabilities": { "egress": true },
        "manifest": {
            "schema": "tofu.node-manifest/v1",
            "node": {
                "id": "file-provider",
                "name": "file-provider",
                "kind": "server",
                "platform": "linux",
                "architecture": "x86_64",
                "boot_id": "http-boot-1",
            },
            "inventory": {
                "generation": 1,
                "discovery_state": "complete",
                "discovery_source": "native",
                "collected_at": now,
                "ttl_seconds": 300,
            },
            "network": {
                "exported_services": [{
                    "service_id": "files",
                    "target": service.target(),
                    "protocol": "http",
                    "bridge_kind": "service_relay",
                }],
                "reachability": [{
                    "source_node_id": "file-provider",
                    "target": service.target(),
                    "access_kind": "native",
                    "protocol": "http",
                    "state": "reachable",
                    "evidence_source": "probe",
                    "observed_at": now,
                    "ttl_seconds": 300,
                    "revision": 1,
                }]
            }
        }
    });
    let (status, _, first) = send_raw(
        address,
        "POST",
        "/api/desktop/poll",
        &provider_headers,
        json!({"agent": provider_agent, "results": [], "streams": []})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["manifest_resync_required"], false, "{first}");

    let admin = [
        ("Authorization", "Bearer owner-token"),
        ("Content-Type", "application/json"),
    ];
    let peer_stream_headers = [
        ("X-Bridge-Secret", "consumer-token"),
        ("Content-Type", "application/json"),
        ("Accept", STREAM_MEDIA_TYPE),
    ];
    let peer_proto_headers = [
        ("X-Bridge-Secret", "consumer-token"),
        ("Content-Type", "application/json"),
        ("Accept", PROTOCOL_MEDIA_TYPE),
    ];
    let peer_body = json!({"node_id": "file-consumer", "url": logical_url}).to_string();

    // 2. Before approval: catalog discovers the service without leaking endpoint,
    //    private raw URL returns 400, named stream returns 404, protocol probe returns null.
    let (status, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(
        catalog["data"]["resource_center"]["discovered"]["services"],
        json!([{
            "id": "files",
            "address": logical_url,
            "reviewable": true,
            "providers": [{"node_id": "file-provider", "protocol": "http"}],
        }])
    );
    assert!(catalog["data"]["resource_center"]["network_resources"].is_null());
    let route_query = format!(
        "/api/v4/resources/network-route?{}",
        url::form_urlencoded::Serializer::new(String::new())
            .append_pair("network", &logical_url)
            .finish()
    );
    let (route_status, _, route_advice) = send_raw(address, "GET", &route_query, &admin, b"").await;
    assert_eq!(route_status, 200, "{route_advice}");
    assert_eq!(
        route_advice["data"]["network"]["state"],
        "approval_required"
    );
    assert!(!route_advice.to_string().contains(endpoint));
    assert_eq!(
        send_raw(
            address,
            "POST",
            PEER_PAGE_PATH,
            &peer_stream_headers,
            json!({"node_id": "file-consumer", "url": endpoint})
                .to_string()
                .as_bytes(),
        )
        .await
        .0,
        400
    );
    assert_eq!(
        send_raw(
            address,
            "POST",
            PEER_PAGE_PATH,
            &peer_stream_headers,
            peer_body.as_bytes(),
        )
        .await
        .0,
        404
    );
    let (status, _, proto) = send_raw(
        address,
        "POST",
        PEER_PAGE_PATH,
        &peer_proto_headers,
        peer_body.as_bytes(),
    )
    .await;
    assert_eq!((status, proto), (200, Value::Null));

    // 3. Owner approves `share_named_service` for paired nodes.
    let reviews = "/api/v4/resources/changes";
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &admin,
        json!({"operation": "share_named_service", "service_id": "files", "paired_nodes": true})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");

    // Protocol probe now reports `"http"`.
    let (status, _, proto) = send_raw(
        address,
        "POST",
        PEER_PAGE_PATH,
        &peer_proto_headers,
        peer_body.as_bytes(),
    )
    .await;
    assert_eq!((status, proto), (200, json!("http")));

    // 4. Spawn in-process mock provider serving `STREAM_COMMAND` via `/api/desktop/workspace-stream/{id}`.
    let payload: Vec<u8> = (0..64 * 1024 + 13).map(|i| (i % 251) as u8).collect();
    let head = PublicPageHead {
        status: 200,
        content_type: "application/octet-stream".into(),
        location: None,
        content_length: Some(payload.len() as u64),
    };
    let mut encoded = head.encode().unwrap();
    encoded.extend_from_slice(&payload);

    let stop_provider = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_provider);
    let worker_encoded = encoded.clone();
    let expected_target = service.target().to_owned();
    let provider_task = tokio::spawn(async move {
        let mut steady = provider_agent;
        steady.as_object_mut().unwrap().remove("manifest");
        let mut results: Vec<Value> = Vec::new();
        while !worker_stop.load(Ordering::Acquire) {
            let batch_results = std::mem::take(&mut results);
            let (status, _, reply) = send_raw(
                address,
                "POST",
                "/api/desktop/poll",
                &[
                    ("X-Bridge-Secret", "provider-token"),
                    ("Content-Type", "application/json"),
                ],
                json!({"agent": steady, "results": batch_results, "streams": []})
                    .to_string()
                    .as_bytes(),
            )
            .await;
            assert_eq!(status, 200, "{reply}");
            let commands = reply["commands"].as_array().cloned().unwrap_or_default();
            if commands.is_empty() {
                tokio::task::yield_now().await;
                continue;
            }
            for cmd in commands {
                assert_eq!(cmd["type"], STREAM_COMMAND);
                assert_eq!(cmd["params"]["target"], FEATURE);
                assert_eq!(cmd["params"]["url"], expected_target);
                let cmd_id = cmd["id"].as_str().unwrap();
                let upload_path = format!("/api/desktop/workspace-stream/{cmd_id}");
                let (upload_status, _, _) = send_raw(
                    address,
                    "PUT",
                    &upload_path,
                    &[("X-Bridge-Secret", "provider-token")],
                    &worker_encoded,
                )
                .await;
                assert_eq!(upload_status, 204);
                results.push(json!({"id": cmd_id, "error": null, "result": {"complete": true}}));
            }
        }
    });

    // Consumer requests the named HTTP stream over `/api/desktop/public-page`.
    let stream_socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut sender, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream_socket))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = http::Request::post(PEER_PAGE_PATH)
        .header("Host", "localhost")
        .header("Accept", STREAM_MEDIA_TYPE)
        .header("Content-Type", "application/json")
        .header("X-Bridge-Secret", "consumer-token")
        .body(http_body_util::Full::new(Bytes::from(peer_body.clone())))
        .unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(10), sender.send_request(req))
        .await
        .expect("named HTTP stream timed out")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], STREAM_MEDIA_TYPE);
    let received = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(received.as_ref(), encoded.as_slice());

    // 5. Revoking the named HTTP service immediately closes peer access (404).
    let (status, _, revoke_draft) = send_raw(
        address,
        "POST",
        reviews,
        &admin,
        json!({"operation": "revoke_http_service", "service_id": "files"})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{revoke_draft}");
    let revoke_confirm = format!(
        "{reviews}/{}/confirm",
        revoke_draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, revoke_receipt) =
        send_raw(address, "POST", &revoke_confirm, &admin, b"{}").await;
    assert_eq!(status, 200, "{revoke_receipt}");
    assert_eq!(revoke_receipt["data"]["state"], "applied");
    assert_eq!(
        send_raw(
            address,
            "POST",
            PEER_PAGE_PATH,
            &peer_stream_headers,
            peer_body.as_bytes(),
        )
        .await
        .0,
        404
    );

    stop_provider.store(true, Ordering::Release);
    let _ = provider_task.await;
    let _ = stop.send(());
    let _ = server.await;
}
