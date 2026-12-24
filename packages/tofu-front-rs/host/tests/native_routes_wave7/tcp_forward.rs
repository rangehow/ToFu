use super::{
    make_principal, new_temp_dir, send_raw, serve, AuthGate, AuthMode, Config, FrontHost, HashMap,
    NativeRoutes, TestValidator, Wave7MockStore,
};
use serde_json::{json, Value};
use std::{process::Stdio, sync::Arc, time::Duration};
use tofu_resource_fabric::network::tcp_service::OPEN_PATH;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::timeout,
};

async fn tcp_origin(greeting: &'static [u8; 5]) -> (String, tokio::task::JoinHandle<()>) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", origin.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = origin.accept().await {
            tokio::spawn(async move {
                // The service speaks before the consumer sends anything.
                if socket.write_all(greeting).await.is_err() {
                    return;
                }
                let mut message = [0; 4];
                if socket.read_exact(&mut message).await.is_err() {
                    return; // Node reachability probe.
                }
                socket.write_all(&message).await.unwrap();
                let mut tail = Vec::new();
                socket.read_to_end(&mut tail).await.unwrap();
                if message == *b"ping" {
                    assert!(tail.is_empty());
                    socket.write_all(b"done").await.unwrap();
                }
            });
        }
    });
    (endpoint, server)
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn paired_and_home_tcp_forward_preserve_duplex_access_and_revocation() {
    let binary = super::native_workspace::resolve_native_node_binary();
    let directory = new_temp_dir("paired-tcp");
    let provider_root = directory.0.join("provider-workspace");
    let consumer_root = directory.0.join("consumer-workspace");
    std::fs::create_dir(&provider_root).unwrap();
    std::fs::create_dir(&consumer_root).unwrap();
    std::fs::write(consumer_root.join("origin.txt"), b"paired workspace").unwrap();
    let (endpoint, server) = tcp_origin(b"ready").await;
    let store = Wave7MockStore::new();
    for (node, key) in [
        ("tcp-provider", "provider-key"),
        ("tcp-consumer", "consumer-key"),
        ("tcp-replacement", "replacement-key"),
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
                "tcp-provider":{"write":true,"exec":true,"gui":false,"egress":true,"codex_login":false},
                "tcp-replacement":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false},
                "tcp-consumer":{"write":true,"exec":true,"gui":false,"egress":false,"codex_login":false}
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
    let node_reads = Arc::new(super::public_page::NodeListReads {
        store: store.clone(),
        count: Default::default(),
        config_reads: Default::default(),
    });
    let routes = NativeRoutes::with_store(node_reads.clone()).with_data_dir(&directory.0);
    let _resource_listener =
        tofu_front_host::resource_egress::Listener::bind(&directory.0, 1, routes.clone(), |pid| {
            pid == std::process::id()
        })
        .unwrap();
    let home_binding = || {
        let data_dir = directory.0.clone();
        tokio::task::spawn_blocking(move || {
            use tofu_resource_fabric::{network::relay_socket, ServiceId};
            let mut control = relay_socket::connect(&data_dir, Duration::from_secs(10))?;
            let id = ServiceId::parse("fixture").unwrap();
            let ports = relay_socket::request_command_tcp_ports(&mut control, 1, &[id])?;
            Ok::<_, std::io::Error>((
                control,
                std::net::SocketAddr::from(([127, 0, 0, 1], ports[0])),
            ))
        })
    };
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
                    "tcp-provider-token".into(),
                    principal("provider-key", &["agents:bridge"]),
                ),
                (
                    "tcp-consumer-token".into(),
                    principal("consumer-key", &["agents:bridge"]),
                ),
                (
                    "tcp-replacement-token".into(),
                    principal("replacement-key", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    )))
    .with_native_routes(routes);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let front = tokio::spawn(async move {
        let _ = serve(listener, host, stopped).await;
    });

    let provider_config = directory.0.join("provider.json");
    std::fs::write(
        &provider_config,
        json!({"agent_id":"tcp-provider",
            "attachments":[{"id":"fixture-provider","label":"Fixture","url":home, "state":"active","secret":"tcp-provider-token"}],
            "share_roots":[{"name":"files", "path":provider_root, "filesystem_id":"provider-volume"}]
        }).to_string(),
    )
    .unwrap();
    for id in ["fixture", "home-only", "unshared", "multi-route"] {
        let offer = Command::new(&binary)
            .args(["config", "share-tcp", id, &endpoint, "--json"])
            .env("TOFU_DESKTOP_CONFIG", &provider_config)
            .output()
            .await
            .unwrap();
        assert!(
            offer.status.success(),
            "{}",
            String::from_utf8_lossy(&offer.stderr)
        );
    }
    // Hold the port without listening. The offer remains visible but cannot
    // serve a connection, even if another fixture allocates ports concurrently.
    let unavailable = tokio::net::TcpSocket::new_v4().unwrap();
    unavailable.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let unavailable_endpoint = format!("tcp://{}", unavailable.local_addr().unwrap());
    let competing_offer = Command::new(&binary)
        .args([
            "config",
            "share-tcp",
            "unshared",
            &unavailable_endpoint,
            "--json",
        ])
        .env("TOFU_DESKTOP_CONFIG", &provider_config)
        .output()
        .await
        .unwrap();
    assert!(
        competing_offer.status.success(),
        "{}",
        String::from_utf8_lossy(&competing_offer.stderr)
    );

    let (alternate_endpoint, alternate_server) = tcp_origin(b"other").await;
    let alternate = Command::new(&binary)
        .args([
            "config",
            "share-tcp",
            "multi-route",
            &alternate_endpoint,
            "--json",
        ])
        .env("TOFU_DESKTOP_CONFIG", &provider_config)
        .output()
        .await
        .unwrap();
    assert!(
        alternate.status.success(),
        "{}",
        String::from_utf8_lossy(&alternate.stderr)
    );
    let delegation = Command::new(&binary)
        .args([
            "config",
            "delegate-public-web",
            "fixture-provider",
            "--json",
        ])
        .env("TOFU_DESKTOP_CONFIG", &provider_config)
        .output()
        .await
        .unwrap();
    assert!(
        delegation.status.success(),
        "{}",
        String::from_utf8_lossy(&delegation.stderr)
    );
    let log_path = directory.0.join("provider.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut provider = Command::new(&binary)
        .args([
            "--server",
            &home,
            "--bridge-token",
            "tcp-provider-token",
            "--allow-egress",
            "--allow-write",
            "--allow-exec",
        ])
        .env("TOFU_DESKTOP_CONFIG", &provider_config)
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            if store.records.lock().unwrap().contains_key(&(
                "desktop.resource_manifest.v1".into(),
                "1:tcp-provider".into(),
            )) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}", std::fs::read_to_string(&log_path).unwrap()));

    let paired = [
        ("X-Bridge-Secret", "tcp-consumer-token"),
        ("Content-Type", "application/json"),
    ];
    let owner = [
        ("Authorization", "Bearer owner-token"),
        ("Content-Type", "application/json"),
    ];
    let request = json!({"node_id":"tcp-consumer","service_id":"fixture"}).to_string();
    assert_eq!(
        send_raw(address, "POST", OPEN_PATH, &paired, request.as_bytes())
            .await
            .0,
        404
    );
    let forged = json!({"node_id":"tcp-provider","service_id":"fixture"}).to_string();
    assert_eq!(
        send_raw(address, "POST", OPEN_PATH, &paired, forged.as_bytes())
            .await
            .0,
        403
    );
    let reviews = "/api/v4/resources/changes";
    let share = json!({"operation":"share_tcp_service","endpoint":endpoint,"service_id":"fixture"});
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        share.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    assert_eq!(
        draft["data"]["preview"]["address"],
        "tofu://service/fixture"
    );
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");

    // A review created before Home command support grants the paired scope only.
    assert_eq!(
        home_binding().await.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let share =
        json!({"operation":"share_named_service","service_id":"fixture","paired_nodes":true});
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        share.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let preview = &draft["data"]["preview"]["intent"];
    assert_eq!(preview["operation"], "share_tcp_service");
    assert_eq!(preview["endpoint"], endpoint);
    assert_eq!(preview["audience"], "home_and_paired_nodes");
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");

    let consumer_config = directory.0.join("consumer.json");
    std::fs::write(&consumer_config, json!({
        "agent_id":"tcp-consumer",
        "share_roots":[{"name":"files","path":consumer_root,"filesystem_id":"consumer-volume"}],
        "attachments":[{"id":"fixture-home","label":"Fixture","url":home,"state":"active","secret":"tcp-consumer-token"}]
    }).to_string()).unwrap();
    let consumer_log_path = directory.0.join("consumer.log");
    let mut consumer = Command::new(&binary)
        .args(["forward", "tofu://service/fixture"])
        .env("TOFU_DESKTOP_CONFIG", &consumer_config)
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&consumer_log_path).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut line = String::new();
    timeout(
        Duration::from_secs(10),
        BufReader::new(consumer.stdout.take().unwrap()).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let local: std::net::SocketAddr = line.trim().parse().unwrap();
    assert!(local.ip().is_loopback());
    let exchange = |destination, greeting: &'static [u8; 5], data: &'static [u8; 4]| async move {
        let mut socket = TcpStream::connect(destination).await.unwrap();
        let mut ready = [0; 5];
        socket.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, greeting);
        socket.write_all(data).await.unwrap();
        let mut reply = [0; 4];
        socket.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, data);
        socket
    };
    let mut first = timeout(Duration::from_secs(15), exchange(local, b"ready", b"ping"))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "provider: {}\nconsumer: {}",
                std::fs::read_to_string(&log_path).unwrap(),
                std::fs::read_to_string(&consumer_log_path).unwrap()
            )
        });
    first.shutdown().await.unwrap();
    let mut tail = Vec::new();
    timeout(Duration::from_secs(15), first.read_to_end(&mut tail))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail, b"done");

    let consumer_node_log = directory.0.join("consumer-node.log");
    let log = std::fs::File::create(&consumer_node_log).unwrap();
    let mut consumer_node = Command::new(&binary)
        .args([
            "--server",
            &home,
            "--bridge-token",
            "tcp-consumer-token",
            "--allow-write",
            "--allow-exec",
        ])
        .env("TOFU_DESKTOP_CONFIG", &consumer_config)
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            if store.records.lock().unwrap().contains_key(&(
                "desktop.resource_manifest.v1".into(),
                "1:tcp-consumer".into(),
            )) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}", std::fs::read_to_string(&consumer_node_log).unwrap()));

    let workspace = fixture_change(address, &owner, json!({
        "operation":"register_workspace", "name":"Consumer project", "workspace_root":consumer_root,
        "workspace_write":true,
        "native":{"node_id":"tcp-consumer", "root_id":"tcp-consumer.files", "filesystem_id":"consumer-volume"}
    })).await;
    let workspace = workspace["data"]["preview"]["workspace_id"]
        .as_str()
        .unwrap();
    let destination = fixture_change(address, &owner, json!({
        "operation":"register_workspace", "name":"Provider project", "workspace_root":provider_root,
        "workspace_write":true, "workspace_exec":true,
        "native":{"node_id":"tcp-provider", "root_id":"tcp-provider.files", "filesystem_id":"provider-volume"}
    })).await;
    let resource = destination["data"]["preview"]["resource_id"]
        .as_str()
        .unwrap();
    fixture_change(address, &owner, json!({
        "operation":"share_tcp_service", "service_id":"home-only", "endpoint":endpoint, "audience":"home_commands"
    })).await;

    let cwd = format!("tofu://workspace/{workspace}/files/");
    let services = json!({"SERVICE_ADDR":"tofu://service/unshared", "ASSET_URL":"https://unshared.example.test/file"});
    let observation_key = (
        "desktop.resource_manifest.v1".into(),
        "1:tcp-provider".into(),
    );
    let network = store.records.lock().unwrap()[&observation_key].0["manifest"]["network"].clone();
    let offers = network["exported_services"].as_array().unwrap();
    assert_eq!(
        offers
            .iter()
            .filter(|offer| offer["service_id"] == "unshared")
            .count(),
        2
    );
    let unavailable_target = format!("tcp-service:unshared:{unavailable_endpoint}");
    assert!(offers
        .iter()
        .any(|offer| offer["target"] == unavailable_target));
    assert!(!network["reachability"]
        .as_array()
        .unwrap()
        .iter()
        .any(|observation| {
            observation["target"] == unavailable_target
                && matches!(
                    observation["state"].as_str(),
                    Some("reachable" | "degraded")
                )
        }));
    let plan = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":services
        }),
    )
    .await
    .unwrap();
    let pending_reviews = plan["execution"]["service_reviews"].as_array().unwrap();
    assert_eq!(pending_reviews.len(), 2);
    let digest = pending_reviews[0]["review_request"]["offer_digest"]
        .as_str()
        .unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(
        pending_reviews[0]["review_request"],
        json!({
            "operation":"share_named_service", "service_id":"tofu://service/unshared", "paired_nodes":true, "offer_digest":digest
        })
    );
    assert!(!pending_reviews[0].to_string().contains(&endpoint));
    assert!(!pending_reviews[0]
        .to_string()
        .contains(&unavailable_endpoint));
    assert_eq!(pending_reviews[0]["consumer"], "tcp-consumer");
    assert!(plan["execution"].get("run_command").is_none());
    let refused = workspace_command(
        &directory.0,
        &json!({
            "workspace":"Consumer project", "services":services
        }),
        "touch unapproved-dependencies-ran",
    )
    .await;
    let tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Refused {
        approval: Some(approval),
        service_reviews,
        ..
    } = refused
    else {
        panic!("The paired command entered before its dependencies were approved.");
    };
    let workspace_request = &plan["execution"]["review_request"];
    assert_eq!(approval.refusal()["review_request"], *workspace_request);
    assert_eq!(
        service_reviews
            .iter()
            .map(|review| review.advice())
            .collect::<Vec<_>>(),
        *pending_reviews
    );
    assert!(!consumer_root.join("unapproved-dependencies-ran").exists());

    let multi_services = json!({"SERVICE_ADDR":"tofu://service/multi-route"});
    let multi = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":multi_services
        }),
    )
    .await
    .unwrap();
    let review = &multi["execution"]["service_reviews"][0];
    assert_eq!(review["reason"], "service_offer_choice_required");
    assert_eq!(review["consumer"], "tcp-consumer");
    assert!(review.get("review_request").is_none());
    assert!(multi["execution"].get("run_command").is_none());
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("network", "tofu://service/multi-route")
        .append_pair("workspace", "Consumer project")
        .finish();
    let uri = format!("/api/v4/resources/network-route?{query}");
    let (status, _, catalog_advice) = send_raw(address, "GET", &uri, &owner, b"").await;
    assert_eq!(status, 200, "{catalog_advice}");
    assert_eq!(catalog_advice["data"]["network"], *review);
    let (status, _, viewer) = send_raw(
        address,
        "GET",
        &uri,
        &[("Authorization", "Bearer route-viewer-token")],
        b"",
    )
    .await;
    assert_eq!(status, 200, "{viewer}");
    assert_eq!(viewer["data"]["network"]["state"], "approval_required");
    assert!(viewer["data"]["network"].get("offer_choices").is_none());
    assert!(!viewer.to_string().contains(&alternate_endpoint));
    let choices = catalog_advice["data"]["network"]["offer_choices"]
        .as_array()
        .unwrap();
    assert_eq!(choices.len(), 2);
    assert!(choices.iter().any(|offer| offer["endpoint"] == endpoint));
    let chosen = choices
        .iter()
        .find(|offer| offer["endpoint"] == alternate_endpoint)
        .unwrap();
    let choice = &chosen["review_request"];
    assert_eq!(choice["operation"], "share_named_service");
    assert_eq!(choice["paired_nodes"], true);
    assert_eq!(choice["offer_digest"].as_str().unwrap().len(), 64);
    let refused = workspace_command(
        &directory.0,
        &json!({
            "workspace":"Consumer project", "services":multi_services
        }),
        "touch ambiguous-command-ran",
    )
    .await;
    let tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Refused {
        service_reviews,
        ..
    } = refused
    else {
        panic!("The paired command entered before the owner chose its destination.");
    };
    assert_eq!(service_reviews[0].advice(), *review);
    assert!(!consumer_root.join("ambiguous-command-ran").exists());
    let select = json!({"operation":"approve_command_access", "changes":[
        multi["execution"]["review_request"], choice,
    ]});
    let (status, _, selected) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        select.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{selected}");
    let selected = &selected["data"]["preview"]["intent"]["changes"][1]["preview"]["intent"];
    assert_eq!(selected["endpoint"], alternate_endpoint);

    let group = json!({"operation":"approve_command_access", "changes":[
        workspace_request, pending_reviews[1]["review_request"], pending_reviews[0]["review_request"],
    ]});
    let group_bytes = group.to_string();
    let draft_count = || {
        store
            .records
            .lock()
            .unwrap()
            .keys()
            .filter(|(namespace, _)| namespace == tofu_resource_fabric::changes::NAMESPACE)
            .count()
    };
    let before = draft_count();
    let mut stale = group.clone();
    stale["changes"][2]["offer_digest"] = json!("0".repeat(64));
    let (status, _, response) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        stale.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 400, "{response}");
    assert!(response["detail"]
        .as_str()
        .unwrap_or_default()
        .contains("selected by placement"));
    assert_eq!(draft_count(), before);
    let (status, _, draft) =
        send_raw(address, "POST", reviews, &owner, group_bytes.as_bytes()).await;
    assert_eq!(status, 201, "{draft}");
    assert_eq!(draft_count(), before + 1);
    let grouped = &draft["data"]["preview"]["intent"];
    assert_eq!(grouped["operation"], "approve_command_access");
    assert_eq!(
        grouped["changes"][0]["workspace_execution_review"]["node_id"],
        "tcp-consumer"
    );
    assert_eq!(
        grouped["changes"][1]["preview"]["intent"]["endpoint"],
        "https://unshared.example.test/file"
    );
    assert_eq!(
        grouped["changes"][2]["preview"]["intent"]["endpoint"],
        endpoint
    );
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let receipt_body = br#"{"follow_delegated_providers":true}"#;
    assert_eq!(
        send_raw(address, "POST", &confirm, &owner, b"{}").await.0,
        400
    );
    let config = (
        tofu_resource_fabric::registered::CONFIG_NAMESPACE.into(),
        "1".into(),
    );
    let original = store.records.lock().unwrap()[&config].clone();
    let policy = ("desktop.device_policy.v1".into(), "1".into());
    store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]["tcp-provider"]
        ["egress"] = false.into();
    let (status, _, denied) = send_raw(address, "POST", &confirm, &owner, receipt_body).await;
    assert_eq!(status, 400, "{denied}");
    assert!(
        denied["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("TCP endpoint"),
        "{denied}"
    );
    assert_eq!(store.records.lock().unwrap()[&config], original);
    store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]["tcp-provider"]
        ["egress"] = true.into();
    let still_pending = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":services
        }),
    )
    .await
    .unwrap();
    assert_eq!(still_pending, plan);
    store
        .lose_resource_receipt
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        send_raw(address, "POST", &confirm, &owner, receipt_body)
            .await
            .0,
        503
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");
    assert_eq!(receipt["data"]["revision"], original.1 + 1);
    let runnable = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":services
        }),
    )
    .await
    .unwrap();
    assert_eq!(runnable["execution"]["run_command"]["services"], services);
    assert_eq!(runnable["execution"]["run_command"]["cwd"], cwd);

    let home_only = json!({"SERVICE_ADDR":"tofu://service/home-only"});
    let pending_extension = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":home_only
        }),
    )
    .await
    .unwrap();
    assert!(pending_extension["execution"].get("run_command").is_none());
    let extension = &pending_extension["execution"]["service_reviews"][0];
    assert_eq!(extension["reason"], "consumer_access_missing");
    assert_eq!(extension["consumer"], "tcp-consumer");
    let extension_request = &extension["review_request"];
    assert_eq!(
        extension_request["operation"],
        "extend_named_service_access"
    );
    assert_eq!(extension_request["service_id"], "tofu://service/home-only");
    assert_eq!(extension_request["consumer"], "tcp-consumer");
    assert_eq!(extension_request["grant"].as_str().unwrap().len(), 64);
    assert!(!extension.to_string().contains(&endpoint));
    let home_advice =
        workspace_placement(&directory.0, json!({"network":"tofu://service/home-only"}))
            .await
            .unwrap();
    assert_eq!(
        home_advice["network"],
        json!({"mode":"service_relay", "consumer":"home",
        "provider":"tcp-provider", "target":"tofu://service/home-only", "protocol":"tcp"})
    );
    let home_root = new_temp_dir("home-tcp-preflight");
    fixture_change(
        address,
        &owner,
        json!({
            "operation":"register_workspace", "name":"Home project", "workspace_root":home_root.0,
            "workspace_write":true,
        }),
    )
    .await;
    let home_placement = json!({"workspace":"Home project", "execute":true, "services":home_only});
    let plan = workspace_placement(&directory.0, home_placement.clone())
        .await
        .unwrap();
    assert_eq!(plan["execution"]["state"], "approval_required");
    let home_address = plan["storage"]["address"].as_str().unwrap();
    let home_pending = workspace_placement(
        &directory.0,
        json!({
            "workspace_candidates":["Home project", "Consumer project"],
            "execute":true, "services":home_only,
        }),
    )
    .await
    .unwrap();
    assert_eq!(home_pending, plan);
    let pending_command = workspace_command(
        &directory.0,
        &json!({
            "workspace_candidates":["Home project", "Consumer project"], "services":home_only,
        }),
        "touch workspace-choice-ran",
    )
    .await;
    assert!(matches!(&pending_command,
        tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Refused { approval: Some(approval), .. }
        if approval.refusal()["review_request"] == plan["execution"]["review_request"]));
    let denied_automatic = workspace_placement(
        &directory.0,
        json!({
            "workspace_candidates":"registered", "execute":true, "services":home_only,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(denied_automatic.code, "no_eligible_resource");
    assert!(denied_automatic
        .reasons
        .iter()
        .all(|reason| !reason.contains(home_address)));
    assert!(denied_automatic
        .reasons
        .iter()
        .any(|reason| reason.contains("owner approval is required")));
    let device_policy = ("desktop.device_policy.v1".into(), "1".into());
    store
        .records
        .lock()
        .unwrap()
        .get_mut(&device_policy)
        .unwrap()
        .0["ceilings"]["tcp-provider"]["egress"] = false.into();
    let blocked = workspace_placement(&directory.0, home_placement).await;
    store
        .records
        .lock()
        .unwrap()
        .get_mut(&device_policy)
        .unwrap()
        .0["ceilings"]["tcp-provider"]["egress"] = true.into();
    assert_eq!(blocked.unwrap_err().code, "network_unavailable");
    let network = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "network":"tofu://service/home-only",
        }),
    )
    .await
    .unwrap();
    assert_eq!(&network["network"], extension);
    let refused = workspace_command(
        &directory.0,
        &json!({"cwd":cwd,"services":home_only}),
        "touch should-not-run",
    )
    .await;
    let tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Refused {
        approval: None,
        service_reviews,
        ..
    } = refused
    else {
        panic!("The paired command entered before the recipient was approved.");
    };
    assert_eq!(service_reviews[0].advice(), *extension);
    assert!(!consumer_root.join("should-not-run").exists());

    let mut tampered = extension_request.clone();
    tampered["consumer"] = json!("tcp-provider");
    assert_eq!(
        send_raw(
            address,
            "POST",
            reviews,
            &owner,
            tampered.to_string().as_bytes()
        )
        .await
        .0,
        400
    );
    let draft = fixture_change(address, &owner, extension_request.clone()).await;
    assert_eq!(draft["data"]["preview"]["intent"]["endpoint"], endpoint);
    assert_eq!(
        draft["data"]["preview"]["intent"]["providers"],
        json!(["tcp-provider"])
    );
    let updated = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project", "execute":true, "services":home_only
        }),
    )
    .await
    .unwrap();
    assert!(updated["execution"].get("service_reviews").is_none());
    assert_eq!(updated["execution"]["run_command"]["cwd"], cwd);
    let other = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Provider project", "network":"tofu://service/home-only",
        }),
    )
    .await
    .unwrap();
    assert_eq!(other["network"]["state"], "approval_required");
    assert_eq!(
        workspace_placement(&directory.0, json!({"network":"tofu://service/home-only"}))
            .await
            .unwrap(),
        home_advice
    );

    let plan = workspace_placement(&directory.0, json!({
        "workspace":"Consumer project", "execute":true, "services":{"SERVICE_ADDR":"tofu://service/fixture"}
    })).await.unwrap();
    assert_eq!(plan["storage"]["address"], cwd);
    assert_eq!(plan["execution"]["node"], "tcp-consumer");
    assert_eq!(
        plan["execution"]["run_command"],
        json!({
            "cwd":cwd, "services":{"SERVICE_ADDR":"tofu://service/fixture"}, "runtimes":[]
        })
    );
    let alternative = workspace_placement(&directory.0, json!({
        "workspace_candidates":["Home project", "Consumer project", cwd],
        "execute":true, "runtimes":["git"], "services":{"SERVICE_ADDR":"tofu://service/fixture"},
        "network":"tofu://service/fixture",
    })).await.unwrap();
    assert_eq!(alternative["execution"]["node"], "tcp-consumer");
    assert_eq!(
        alternative["execution"]["run_command"],
        json!({
            "cwd":cwd, "runtimes":["git"], "services":{"SERVICE_ADDR":"tofu://service/fixture"}
        })
    );
    assert_eq!(alternative["network"]["consumer"], "tcp-consumer");
    let automatic = workspace_placement(
        &directory.0,
        json!({
            "workspace_candidates":"registered", "execute":true, "runtimes":["git"],
            "services":{"SERVICE_ADDR":"tofu://service/fixture"},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        automatic["execution"]["run_command"]["runtimes"],
        json!(["git"])
    );
    assert!(matches!(
        automatic["execution"]["node"].as_str(),
        Some("tcp-consumer" | "tcp-provider")
    ));
    assert!(!store
        .records
        .lock()
        .unwrap()
        .keys()
        .any(|(namespace, _)| namespace == "resource_fabric.workspace_write.v1"));
    check_workspace_tcp(&directory.0, &updated, "tcp-consumer", None).await;
    let direct = json!({"execution":{"run_command":{
        "workspace_candidates":["Home project", "Consumer project", "Provider project"],
        "runtimes":["git"], "services":{
            "SERVICE_ADDR":"tofu://service/fixture",
            "ASSET_URL":"https://unshared.example.test/file",
        }
    }}});
    check_workspace_tcp(&directory.0, &direct, "tcp-consumer", Some(&cwd)).await;
    let failed = workspace_command(&directory.0, &direct["execution"]["run_command"],
        r#"case "$ASSET_URL" in http://127.0.0.1:*) ;; *) exit 18 ;; esac; touch workspace-choice-ran; exit 19"#).await;
    assert!(
        matches!(failed, tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Finished {
        workspace: Some(address), node, output,
    } if address == cwd && node.as_str() == "tcp-consumer" && output.exit_code == Some(19))
    );
    assert!(consumer_root.join("workspace-choice-ran").exists());
    assert!(!provider_root.join("workspace-choice-ran").exists());
    assert!(!home_root.0.join("workspace-choice-ran").exists());
    std::fs::remove_file(consumer_root.join("workspace-choice-ran")).unwrap();
    let named = json!({"execution":{"run_command":{"workspace":"Consumer project",
        "runtimes":["git"], "services":{"SERVICE_ADDR":"tofu://service/fixture"}}}});
    check_workspace_tcp(&directory.0, &named, "tcp-consumer", None).await;
    stop_workspace_tcp(&directory.0, &cwd, &consumer_root).await;
    let before = draft_count();
    let before_config = store.records.lock().unwrap()[&config].clone();
    let move_selection = json!({"workspace":cwd,"destination_node":"tcp-provider"});
    let move_advice = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":move_selection,
            "runtimes":["git"],
            "services":{"SERVICE_ADDR":"tofu://service/fixture"},
        }),
    )
    .await
    .unwrap();
    assert_eq!(move_advice["evidence"], "proposed_workspace_move");
    let proposed = &move_advice["workspace_move"];
    assert_eq!(proposed["address"], cwd);
    assert_eq!(proposed["source"]["node"], "tcp-consumer");
    assert_eq!(proposed["destination"]["node"], "tcp-provider");
    assert_eq!(proposed["execution"], json!({"state":"authorized"}));
    assert_eq!(proposed["runtimes"]["state"], "available");
    assert_eq!(proposed["network"]["state"], "authorized");

    let before_reads = node_reads.count.load(std::sync::atomic::Ordering::SeqCst);
    let automatic = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":{"workspace":cwd},
            "runtimes":["git"],
            "services":{"SERVICE_ADDR":"tofu://service/fixture"},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        node_reads.count.load(std::sync::atomic::Ordering::SeqCst) - before_reads,
        1
    );
    assert_eq!(automatic, move_advice);

    let move_with_home_service =
        json!({"workspace_move":{"workspace":cwd}, "runtimes":["git"], "services":home_only});
    let awaiting_access = workspace_placement(&directory.0, move_with_home_service.clone())
        .await
        .unwrap();
    eprintln!(
        "Workspace migration awaiting service access: {} compact JSON bytes",
        awaiting_access.to_string().len()
    );
    let pending = &awaiting_access["workspace_move"];
    assert_eq!(pending["state"], "network_approval_required");
    assert_eq!(pending["destination"]["node"], "tcp-provider");
    assert_eq!(pending["execution"]["state"], "authorized");
    assert!(pending.get("review_request").is_none());
    let recheck = &pending["recheck"];
    assert_eq!(recheck["workspace_move"]["workspace"], cwd);
    assert_eq!(
        recheck["workspace_move"]["destination_node"],
        "tcp-provider"
    );
    assert_eq!(recheck["runtimes"], json!(["git"]));
    assert_eq!(recheck["services"], home_only);
    let recheck_endpoint = "/api/v4/resources/workspace-move";
    assert_eq!(
        send_raw(
            address,
            "POST",
            recheck_endpoint,
            &owner,
            move_with_home_service.to_string().as_bytes()
        )
        .await
        .0,
        400
    );
    let (status, _, unchanged) = send_raw(
        address,
        "POST",
        recheck_endpoint,
        &owner,
        recheck.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{unchanged}");
    assert_eq!(unchanged["data"]["workspace_move"], *pending);
    let (status, _, viewer) = send_raw(
        address,
        "POST",
        recheck_endpoint,
        &[("Authorization", "Bearer route-viewer-token")],
        recheck.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{viewer}");
    assert!(viewer["data"]["workspace_move"].get("recheck").is_none());
    assert!(viewer["data"]["workspace_move"]["network"]
        .get("service_reviews")
        .is_none());
    let unavailable = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":{"workspace":cwd}, "services":home_only,
            "runtimes":["missing-toolchain-fixture"],
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(
        unavailable.code,
        tofu_resource_fabric::error::codes::NO_CANDIDATE
    );
    assert!(unavailable
        .reasons
        .iter()
        .any(|reason| reason.contains("missing-toolchain-fixture")));

    let blocked = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":move_selection,
            "runtimes":["missing-toolchain-fixture"],
            "services":home_only,
        }),
    )
    .await
    .unwrap();
    let proposed = &blocked["workspace_move"];
    assert_eq!(proposed["runtimes"]["state"], "unavailable");
    assert_eq!(proposed["network"]["state"], "approval_required");
    let review = &proposed["network"]["service_reviews"][0];
    assert_eq!(review["consumer"], "tcp-provider");
    assert_eq!(
        review["review_request"]["operation"],
        "extend_named_service_access"
    );
    assert_eq!(
        pending["network"]["service_reviews"],
        proposed["network"]["service_reviews"]
    );
    assert_eq!(draft_count(), before);
    assert_eq!(store.records.lock().unwrap()[&config], before_config);
    assert!(!provider_root.join("origin.txt").exists());

    fixture_change(
        address,
        &owner,
        pending["network"]["service_reviews"][0]["review_request"].clone(),
    )
    .await;
    let before_recheck = draft_count();
    let (status, _, rechecked) = send_raw(
        address,
        "POST",
        recheck_endpoint,
        &owner,
        recheck.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{rechecked}");
    let resumed_move = &rechecked["data"]["workspace_move"];
    assert_eq!(resumed_move["network"]["state"], "authorized");
    assert_eq!(resumed_move["runtimes"]["required"], json!(["git"]));
    assert_eq!(
        resumed_move["review_request"]["selection"],
        recheck["workspace_move"]
    );
    assert_eq!(draft_count(), before_recheck);
    assert!(!provider_root.join("origin.txt").exists());
    let unblocked = workspace_placement(&directory.0, move_with_home_service)
        .await
        .unwrap();
    let unblocked = &unblocked["workspace_move"];
    assert_eq!(unblocked["destination"]["node"], "tcp-provider");
    assert_eq!(unblocked["network"]["state"], "authorized");
    assert!(unblocked.get("state").is_none());
    assert_eq!(
        unblocked["review_request"]["selection"]["destination_directory"],
        resource
    );

    fixture_change(address, &owner, json!({
        "operation":"share_tcp_service","service_id":"multi-route","endpoint":endpoint,"audience":"home_commands",
    })).await;
    let provider_review = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Provider project","network":"tofu://service/multi-route"
        }),
    )
    .await
    .unwrap();
    fixture_change(
        address,
        &owner,
        provider_review["network"]["review_request"].clone(),
    )
    .await;
    let consumer_review = workspace_placement(
        &directory.0,
        json!({
            "workspace":"Consumer project","network":"tofu://service/multi-route"
        }),
    )
    .await
    .unwrap();
    assert_eq!(consumer_review["network"]["state"], "approval_required");
    let preferred_ready = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":{"workspace":"Home project"},
            "services":{"SERVICE_ADDR":"tofu://service/multi-route"},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        preferred_ready["workspace_move"]["destination"]["node"],
        "tcp-provider"
    );
    assert!(preferred_ready["workspace_move"]["review_request"].is_object());

    let grants_before = store.records.lock().unwrap()[&config].0["grants"].clone();
    let requirements = json!({"runtimes":["git"],"services":home_only});
    fixture_change(
        address,
        &owner,
        json!({
            "operation":"set_workspace_requirements",
            "workspace":"Consumer project",
            "workspace_requirements":requirements,
        }),
    )
    .await;
    assert_eq!(
        store.records.lock().unwrap()[&config].0["grants"],
        grants_before
    );
    let (status, _, changed) = send_raw(
        address,
        "POST",
        recheck_endpoint,
        &owner,
        recheck.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 409, "{changed}");
    eprintln!(
        "Saved workspace requirements: {} compact JSON bytes",
        requirements.to_string().len()
    );
    let by_name = json!({"execution":{"run_command":{"workspace":"Consumer project"}}});
    check_workspace_tcp(&directory.0, &by_name, "tcp-consumer", None).await;
    let (status, _, stale) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        unblocked["review_request"].to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 400, "{stale}");

    let inherited = workspace_placement(
        &directory.0,
        json!({
            "workspace_move":{"workspace":cwd}
        }),
    )
    .await
    .unwrap();
    let inherited = &inherited["workspace_move"];
    assert_eq!(inherited["destination"]["node"], "tcp-provider");
    assert_eq!(inherited["runtimes"]["required"], json!(["git"]));
    assert_eq!(inherited["network"]["state"], "authorized");
    let (status, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &owner, b"").await;
    assert_eq!(status, 200, "{catalog}");
    let workspace = catalog["data"]["resource_center"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["name"] == "Consumer project")
        .unwrap();
    assert_eq!(workspace["requirements"], requirements);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("workspace", &cwd)
        .finish();
    let route = format!("/api/v4/resources/workspace-move?{query}");
    let before = draft_count();
    let before_config = store.records.lock().unwrap()[&config].clone();
    let (status, headers, catalog_preview) = send_raw(address, "GET", &route, &owner, b"").await;
    assert_eq!(status, 200, "{catalog_preview}");
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(catalog_preview["data"]["workspace_move"], *inherited);
    let (status, _, viewer) = send_raw(
        address,
        "GET",
        &route,
        &[("Authorization", "Bearer route-viewer-token")],
        b"",
    )
    .await;
    assert_eq!(status, 200, "{viewer}");
    assert_eq!(
        viewer["data"]["workspace_move"]["network"]["state"],
        "authorized"
    );
    assert!(viewer["data"]["workspace_move"]
        .get("review_request")
        .is_none());
    assert_eq!(
        send_raw(
            address,
            "GET",
            &format!("{route}&workspace_exec=1"),
            &owner,
            b""
        )
        .await
        .0,
        400
    );
    assert_eq!(draft_count(), before);
    assert_eq!(store.records.lock().unwrap()[&config], before_config);
    assert!(!provider_root.join("origin.txt").exists());
    fixture_change(
        address,
        &owner,
        catalog_preview["data"]["workspace_move"]["review_request"].clone(),
    )
    .await;
    let remembered = workspace_placement(&directory.0, json!({"workspace":cwd,"execute":true}))
        .await
        .unwrap();
    assert_eq!(
        remembered["execution"]["run_command"],
        json!({
            "cwd":cwd, "runtimes":["git"],"services":home_only,
        })
    );
    check_workspace_tcp(&directory.0, &by_name, "tcp-provider", None).await;
    let empty_services = workspace_command(
        &directory.0,
        &json!({"cwd":cwd,"services":{}}),
        r#"test -z "${SERVICE_ADDR+x}""#,
    )
    .await;
    assert!(
        matches!(&empty_services, tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Finished { node, output, .. }
        if node.as_str() == "tcp-provider" && output.exit_code == Some(0)),
        "{empty_services:?}"
    );
    assert_eq!(
        std::fs::read(provider_root.join("origin.txt")).unwrap(),
        b"paired workspace"
    );
    let plan = workspace_placement(
        &directory.0,
        json!({
            "workspace":cwd, "execute":true, "services":{"SERVICE_ADDR":"tofu://service/fixture"}
        }),
    )
    .await
    .unwrap();
    assert_eq!(plan["execution"]["run_command"]["cwd"], cwd);
    assert_eq!(plan["execution"]["node"], "tcp-provider");
    let advice = workspace_placement(
        &directory.0,
        json!({
            "workspace":cwd, "network":"tofu://service/fixture",
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        advice["network"],
        json!({"mode":"service_relay", "consumer":"tcp-provider",
        "provider":"tcp-provider", "target":"tofu://service/fixture", "protocol":"tcp"})
    );
    check_workspace_tcp(&directory.0, &plan, "tcp-provider", None).await;
    consumer_node.kill().await.unwrap();

    let mut old_active = timeout(Duration::from_secs(15), exchange(local, b"ready", b"keep"))
        .await
        .unwrap();
    let (closed_control, closed_local) = home_binding().await.unwrap().unwrap();
    let mut closed_stream = timeout(
        Duration::from_secs(15),
        exchange(closed_local, b"ready", b"keep"),
    )
    .await
    .unwrap();
    drop(closed_control);
    assert_eq!(
        timeout(Duration::from_secs(10), closed_stream.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(TcpStream::connect(closed_local).await.is_err());

    let (_home_control, home_local) = home_binding().await.unwrap().unwrap();
    let mut old_home_active = timeout(
        Duration::from_secs(15),
        exchange(home_local, b"ready", b"keep"),
    )
    .await
    .unwrap();
    let (replacement_endpoint, replacement_server) = tcp_origin(b"moved").await;
    let replacement_config = directory.0.join("replacement.json");
    std::fs::write(&replacement_config, r#"{"agent_id":"tcp-replacement"}"#).unwrap();
    let offered = Command::new(&binary)
        .args([
            "config",
            "share-tcp",
            "fixture",
            &replacement_endpoint,
            "--json",
        ])
        .env("TOFU_DESKTOP_CONFIG", &replacement_config)
        .output()
        .await
        .unwrap();
    assert!(
        offered.status.success(),
        "{}",
        String::from_utf8_lossy(&offered.stderr)
    );
    let mut replacement = Command::new(&binary)
        .args([
            "--server",
            &home,
            "--bridge-token",
            "tcp-replacement-token",
            "--allow-egress",
        ])
        .env("TOFU_DESKTOP_CONFIG", &replacement_config)
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let replacement_node = ("desktop.node.v1".into(), "1:tcp-replacement".into());
    store
        .records
        .lock()
        .unwrap()
        .get_mut(&replacement_node)
        .unwrap()
        .0["name"] = json!("Replacement");
    timeout(Duration::from_secs(20), async {
        loop {
            if store.records.lock().unwrap().contains_key(&(
                "desktop.resource_manifest.v1".into(),
                "1:tcp-replacement".into(),
            )) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let selection = json!({"operation":"move_service","service_id":"tofu://service/fixture","destination_node":"Replacement"});
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        selection.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    assert_eq!(
        draft["data"]["preview"]["address"],
        "tofu://service/fixture"
    );
    let intent = &draft["data"]["preview"]["intent"];
    assert_eq!(intent["destination_node"], "tcp-replacement");
    assert_eq!(intent["endpoint"], replacement_endpoint);
    assert_eq!(intent["sources"], json!([["tcp-provider", endpoint]]));
    assert!(!draft.to_string().contains("replacement-key"));
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    store
        .records
        .lock()
        .unwrap()
        .get_mut(&replacement_node)
        .unwrap()
        .0["credentialId"] = json!("different-key");
    let (status, _, _) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    store
        .records
        .lock()
        .unwrap()
        .get_mut(&replacement_node)
        .unwrap()
        .0["credentialId"] = json!("replacement-key");
    assert_eq!(status, 400);
    drop(
        timeout(Duration::from_secs(15), exchange(local, b"ready", b"keep"))
            .await
            .unwrap(),
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");
    for socket in [&mut old_active, &mut old_home_active] {
        assert_eq!(
            timeout(Duration::from_secs(10), socket.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    let mut active = timeout(Duration::from_secs(15), exchange(local, b"moved", b"keep"))
        .await
        .unwrap();
    let mut home_active = timeout(
        Duration::from_secs(15),
        exchange(home_local, b"moved", b"keep"),
    )
    .await
    .unwrap();
    let revoke = json!({"operation":"revoke_tcp_service","service_id":"fixture"});
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner,
        revoke.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");
    assert_eq!(
        timeout(Duration::from_secs(15), active.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        send_raw(address, "POST", OPEN_PATH, &paired, request.as_bytes())
            .await
            .0,
        404
    );
    assert_eq!(
        timeout(Duration::from_secs(10), home_active.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        home_binding().await.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    fixture_change(
        address,
        &owner,
        json!({
            "operation":"revoke_tcp_service", "service_id":"home-only",
        }),
    )
    .await;
    let refused = workspace_command(
        &directory.0,
        &by_name["execution"]["run_command"],
        "touch should-not-run-after-revoke",
    )
    .await;
    assert!(
        matches!(
            &refused,
            tofu_resource_fabric::workspace_execution::WorkspaceExecReply::Refused { .. }
        ),
        "{refused:?}"
    );
    assert!(!provider_root.join("should-not-run-after-revoke").exists());
    consumer.kill().await.unwrap();
    provider.kill().await.unwrap();
    replacement.kill().await.unwrap();
    stop.send(()).unwrap();
    front.await.unwrap();
    server.abort();
    alternate_server.abort();
    replacement_server.abort();
}

pub(super) async fn fixture_change(
    address: std::net::SocketAddr,
    owner: &[(&str, &str)],
    body: serde_json::Value,
) -> serde_json::Value {
    let reviews = "/api/v4/resources/changes";
    let (status, _, draft) =
        send_raw(address, "POST", reviews, owner, body.to_string().as_bytes()).await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, applied) = send_raw(address, "POST", &confirm, owner, b"{}").await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["data"]["state"], "applied", "{applied}");
    draft
}

pub(super) async fn workspace_placement(
    data: &std::path::Path,
    input: Value,
) -> tofu_resource_fabric::error::Result<Value> {
    use tofu_resource_fabric::{network::relay_socket, placement_advice::AdviceRequest};
    let data = data.to_path_buf();
    let request = AdviceRequest::parse(&input)?;
    tokio::task::spawn_blocking(move || {
        let control = relay_socket::connect(&data, Duration::from_secs(20)).unwrap();
        relay_socket::request_placement(control, 1, &request).unwrap()
    })
    .await
    .unwrap()
}

pub(super) async fn workspace_command(
    data: &std::path::Path,
    inputs: &Value,
    command: &str,
) -> tofu_resource_fabric::workspace_execution::WorkspaceExecReply {
    use tofu_resource_fabric::{
        command_services::CommandServices,
        network::relay_socket,
        workspace::WorkspaceSelector,
        workspace_execution::{WorkspaceExecRequest, WorkspaceRequirementInheritance},
    };
    let services = CommandServices::from_tool(inputs.get("services")).unwrap();
    let request = WorkspaceExecRequest {
        uri: inputs["cwd"].as_str().unwrap_or_default().into(),
        selection: inputs["workspace"]
            .as_str()
            .map(|workspace| WorkspaceSelector {
                workspace: workspace.into(),
                path: None,
            }),
        workspace_candidates: inputs
            .get("workspace_candidates")
            .map(|candidates| serde_json::from_value(candidates.clone()).unwrap()),
        home_runtime_path: inputs["home_runtime_path"].as_str().map(str::to_owned),
        runtimes: inputs
            .get("runtimes")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .unwrap()
            .unwrap_or_default(),
        inherit: WorkspaceRequirementInheritance {
            runtimes: inputs.get("runtimes").is_none(),
            services: inputs.get("services").is_none(),
        },
        command: command.into(),
        timeout_seconds: Some(15.0),
        home_only: false,
        services,
    };
    let data = data.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let control = relay_socket::connect(&data, Duration::from_secs(20)).unwrap();
        relay_socket::request_workspace_exec(control, 1, &request).unwrap()
    })
    .await
    .unwrap()
}

async fn check_workspace_tcp(
    data: &std::path::Path,
    plan: &Value,
    expected_node: &str,
    expected_workspace: Option<&str>,
) {
    use tofu_resource_fabric::workspace_execution::WorkspaceExecReply;
    let script = r#"bash -ec 'IFS=: read -r host port <<< "$SERVICE_ADDR"; exec 3<>"/dev/tcp/$host/$port"; IFS= read -r -N 5 hello <&3; printf work >&3; IFS= read -r -N 4 echo <&3; printf "%s %s %s\n" "$hello" "$echo" "$SERVICE_ADDR"'"#;
    let inputs = &plan["execution"]["run_command"];
    let result = workspace_command(data, inputs, script).await;
    let WorkspaceExecReply::Finished {
        node,
        output,
        workspace,
    } = result
    else {
        panic!("Workspace service command failed: {result:?}");
    };
    assert_eq!(node.as_str(), expected_node);
    assert_eq!(workspace.as_deref(), expected_workspace);
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    let address: std::net::SocketAddr = output
        .stdout
        .trim()
        .strip_prefix("ready work ")
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    assert!(TcpStream::connect(address).await.is_err());
}

async fn stop_workspace_tcp(data: &std::path::Path, cwd: &str, workspace_root: &std::path::Path) {
    use std::io::Write;
    use tofu_resource_fabric::{
        command_services::CommandServices,
        network::relay_socket::{self, WORKSPACE_EXEC_STOP},
        workspace_execution::{WorkspaceExecReply, WorkspaceExecRequest},
    };
    let services =
        CommandServices::from_tool(Some(&json!({"SERVICE_ADDR":"tofu://service/fixture"})))
            .unwrap();
    let script = r#"bash -ec 'IFS=: read -r host port <<< "$SERVICE_ADDR"; exec 3<>"/dev/tcp/$host/$port"; IFS= read -r -N 5 hello <&3; printf work >&3; IFS= read -r -N 4 echo <&3; printf "%s" "$SERVICE_ADDR" > active-port; sleep 30; touch after-stop'"#;
    let req = WorkspaceExecRequest {
        uri: cwd.into(),
        selection: None,
        workspace_candidates: None,
        home_runtime_path: None,
        runtimes: Default::default(),
        inherit: Default::default(),
        command: script.into(),
        timeout_seconds: Some(45.0),
        home_only: false,
        services,
    };
    let mut control = relay_socket::connect(data, Duration::from_secs(20)).unwrap();
    relay_socket::send_workspace_exec(&mut control, 1, &req).unwrap();
    let reader = control.try_clone().unwrap();
    let reply =
        tokio::task::spawn_blocking(move || relay_socket::receive_workspace_exec(reader).unwrap());
    let socket = timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(address) = std::fs::read_to_string(workspace_root.join("active-port")) {
                if let Ok(socket) = address.parse::<std::net::SocketAddr>() {
                    break socket;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("The command exchanged data before publishing its port.");
    control.write_all(&[WORKSPACE_EXEC_STOP]).unwrap();
    let reply = timeout(Duration::from_secs(15), reply)
        .await
        .unwrap()
        .unwrap();
    assert!(
        match &reply {
            WorkspaceExecReply::Stopped { entered: true } => true,
            WorkspaceExecReply::Finished { output, .. } => output.cancelled,
            _ => false,
        },
        "{reply:?}"
    );
    assert!(TcpStream::connect(socket).await.is_err());
    assert!(!workspace_root.join("after-stop").exists());
}

/// Hermetic non-ignored protocol test exercising the full `FrontHost` <->
/// `desktop_domain` TCP forward wire path (`/api/desktop/poll`, `share_tcp_service`,
/// `/api/desktop/tcp-forward`, `OPEN_COMMAND`, full-duplex `/api/desktop/workspace-stream/{id}`
/// GET + PUT streams for both paired nodes and Home commands, and `revoke_tcp_service`)
/// using an in-process mock paired provider node.
#[tokio::test]
async fn hermetic_mock_node_tcp_forward_duplex_relay_and_revocation() {
    use bytes::Bytes;
    use http::{Method, StatusCode};
    use http_body_util::{BodyExt, Empty};
    use hyper::body::Frame;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_resource_fabric::{
        network::{
            relay_socket,
            tcp_service::{TcpService, FEATURE, OPEN_COMMAND},
        },
        ServiceId,
    };
    use tokio::sync::mpsc;

    struct ChannelBody {
        rx: mpsc::UnboundedReceiver<Bytes>,
    }

    impl hyper::body::Body for ChannelBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    async fn open_download_stream(
        address: std::net::SocketAddr,
        stream_id: &str,
        secret: &str,
    ) -> hyper::body::Incoming {
        let sock = TcpStream::connect(address).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(sock))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .method(Method::GET)
            .uri(format!("/api/desktop/workspace-stream/{stream_id}"))
            .header("Host", "localhost")
            .header("X-Bridge-Secret", secret)
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body()
    }

    async fn open_upload_stream(
        address: std::net::SocketAddr,
        stream_id: &str,
        secret: &str,
    ) -> (
        mpsc::UnboundedSender<Bytes>,
        tokio::task::JoinHandle<StatusCode>,
    ) {
        let sock = TcpStream::connect(address).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(sock))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let req = http::Request::builder()
            .method(Method::PUT)
            .uri(format!("/api/desktop/workspace-stream/{stream_id}"))
            .header("Host", "localhost")
            .header("X-Bridge-Secret", secret)
            .body(ChannelBody { rx })
            .unwrap();
        let handle = tokio::spawn(async move {
            let resp = sender.send_request(req).await.unwrap();
            resp.status()
        });
        (tx, handle)
    }

    let directory = new_temp_dir("hermetic-tcp-forward");
    let (endpoint, origin_server) = tcp_origin(b"ready").await;
    let service_id = ServiceId::parse("fixture").unwrap();
    let tcp_service = TcpService::parse(&service_id, &endpoint).unwrap();

    let store = Wave7MockStore::new();
    for (node, key) in [
        ("tcp-provider", "provider-key"),
        ("tcp-consumer", "consumer-key"),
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
                    "tcp-provider":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false},
                    "tcp-consumer":{"write":false,"exec":false,"gui":false,"egress":false,"codex_login":false}
                }
            }),
            1,
        ),
    );
    let principal = |id, scopes: &[&str]| {
        let mut p = make_principal(1, id, scopes, false);
        p.tenant_id = None;
        p
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&directory.0);
    let _relay =
        tofu_front_host::resource_egress::Listener::bind(&directory.0, 1, routes.clone(), |pid| {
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
                    "tcp-provider-token".into(),
                    principal("provider-key", &["agents:bridge"]),
                ),
                (
                    "tcp-consumer-token".into(),
                    principal("consumer-key", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    )))
    .with_native_routes(routes);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let front = tokio::spawn(async move {
        let _ = serve(listener, host, stopped).await;
    });

    // 1. Mock provider registers its TCP service offer via `/api/desktop/poll`.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let provider_agent = json!({
        "agent_id": "tcp-provider",
        "protocol_version": 3,
        "execution_slots": 0,
        "active_command_ids": [],
        "protocol_features": {
            "resource_manifest": 1,
            (FEATURE): 1,
        },
        "capabilities": { "egress": true },
        "manifest": {
            "schema": "tofu.node-manifest/v1",
            "node": {
                "id": "tcp-provider",
                "name": "tcp-provider",
                "kind": "server",
                "platform": "linux",
                "architecture": "x86_64",
                "boot_id": "tcp-boot-1",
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
                    "service_id": "fixture",
                    "target": tcp_service.target(),
                    "protocol": "tcp",
                    "bridge_kind": "service_relay",
                }],
                "reachability": [{
                    "source_node_id": "tcp-provider",
                    "target": tcp_service.target(),
                    "access_kind": "native",
                    "protocol": "tcp",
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
        &[
            ("X-Bridge-Secret", "tcp-provider-token"),
            ("Content-Type", "application/json"),
        ],
        json!({"agent": provider_agent, "results": [], "streams": []})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["manifest_resync_required"], false, "{first}");

    let owner_headers = [
        ("Authorization", "Bearer owner-token"),
        ("Content-Type", "application/json"),
    ];
    let consumer_headers = [
        ("X-Bridge-Secret", "tcp-consumer-token"),
        ("Content-Type", "application/json"),
    ];
    let open_req = json!({"node_id": "tcp-consumer", "service_id": "fixture"}).to_string();

    // 2. Fail-closed authorization before sharing: 401 unauthenticated, 404 unshared, 403 forged node.
    assert_eq!(
        send_raw(address, "POST", OPEN_PATH, &[], open_req.as_bytes())
            .await
            .0,
        401
    );
    assert_eq!(
        send_raw(
            address,
            "POST",
            OPEN_PATH,
            &consumer_headers,
            open_req.as_bytes(),
        )
        .await
        .0,
        404
    );
    assert_eq!(
        send_raw(
            address,
            "POST",
            OPEN_PATH,
            &consumer_headers,
            json!({"node_id": "tcp-provider", "service_id": "fixture"})
                .to_string()
                .as_bytes(),
        )
        .await
        .0,
        403
    );

    // 3. Owner approves `share_tcp_service` for both Home and paired nodes.
    let reviews = "/api/v4/resources/changes";
    let (status, _, draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner_headers,
        json!({
            "operation": "share_tcp_service",
            "endpoint": endpoint,
            "service_id": "fixture",
            "audience": "home_and_paired_nodes",
        })
        .to_string()
        .as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{reviews}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &owner_headers, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");

    // 4. Spawn in-process mock provider handling `OPEN_COMMAND` and bridging full-duplex TCP streams.
    let stop_provider = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_provider);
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
                    ("X-Bridge-Secret", "tcp-provider-token"),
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
                assert_eq!(cmd["type"], OPEN_COMMAND);
                let cmd_id = cmd["id"].as_str().unwrap().to_owned();
                let target = cmd["params"]["target"].as_str().unwrap().to_owned();
                let parsed = TcpService::from_target(&target).expect("valid tcp target");
                let (host, port) = parsed.connect_address();
                let origin = TcpStream::connect((host, port)).await.unwrap();
                let (mut origin_read, mut origin_write) = origin.into_split();
                let dl_id = cmd["params"]["streams"]["download"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let ul_id = cmd["params"]["streams"]["upload"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                // Attach provider download + upload concurrently with returning `connected: true`.
                tokio::spawn(async move {
                    let mut dl = open_download_stream(address, &dl_id, "tcp-provider-token").await;
                    let (ul_tx, ul_done) =
                        open_upload_stream(address, &ul_id, "tcp-provider-token").await;
                    let c_to_o = tokio::spawn(async move {
                        while let Some(Ok(frame)) = dl.frame().await {
                            if let Ok(data) = frame.into_data() {
                                if origin_write.write_all(&data).await.is_err() {
                                    break;
                                }
                            }
                        }
                        let _ = origin_write.shutdown().await;
                    });
                    let o_to_c = tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = origin_read.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if ul_tx.send(Bytes::copy_from_slice(&buf[..n])).is_err() {
                                break;
                            }
                        }
                        drop(ul_tx);
                        let _ = ul_done.await;
                    });
                    let _ = tokio::join!(c_to_o, o_to_c);
                });
                results.push(json!({"id": cmd_id, "error": null, "result": {"connected": true}}));
            }
        }
    });

    // 5. Paired-node duplex forward: receive server-first "ready", send "ping", receive "ping" + "done".
    let (status, _, opened) = timeout(
        Duration::from_secs(10),
        send_raw(
            address,
            "POST",
            OPEN_PATH,
            &consumer_headers,
            open_req.as_bytes(),
        ),
    )
    .await
    .expect("paired tcp-forward open timed out");
    assert_eq!(status, 200, "{opened}");
    let consumer_dl = opened["download"].as_str().unwrap().to_owned();
    let consumer_ul = opened["upload"].as_str().unwrap().to_owned();

    let (mut dl_body, (ul_tx, ul_done)) = tokio::join!(
        open_download_stream(address, &consumer_dl, "tcp-consumer-token"),
        open_upload_stream(address, &consumer_ul, "tcp-consumer-token"),
    );
    let mut received = Vec::new();
    timeout(Duration::from_secs(10), async {
        while received.len() < 5 {
            let frame = dl_body.frame().await.expect("greeting frame").unwrap();
            if let Ok(data) = frame.into_data() {
                received.extend_from_slice(&data);
            }
        }
    })
    .await
    .expect("timed out waiting for server-first greeting");
    assert_eq!(&received[..5], b"ready");
    ul_tx.send(Bytes::from_static(b"ping")).unwrap();
    drop(ul_tx);
    assert_eq!(
        timeout(Duration::from_secs(10), ul_done)
            .await
            .expect("upload finish")
            .unwrap(),
        StatusCode::NO_CONTENT
    );
    timeout(Duration::from_secs(10), async {
        while let Some(frame) = dl_body.frame().await {
            if let Ok(data) = frame.unwrap().into_data() {
                received.extend_from_slice(&data);
            }
        }
    })
    .await
    .expect("timed out draining echo + tail");
    assert_eq!(&received, b"readypingdone");

    // 6. Home command duplex forward through the local relay socket.
    let data_dir = directory.0.clone();
    let (_control, local_port) = tokio::task::spawn_blocking(move || {
        let mut control = relay_socket::connect(&data_dir, Duration::from_secs(10))?;
        let id = ServiceId::parse("fixture").unwrap();
        let ports = relay_socket::request_command_tcp_ports(&mut control, 1, &[id])?;
        Ok::<_, std::io::Error>((
            control,
            std::net::SocketAddr::from(([127, 0, 0, 1], ports[0])),
        ))
    })
    .await
    .unwrap()
    .unwrap();
    let mut home_sock = TcpStream::connect(local_port).await.unwrap();
    let mut greeting = [0u8; 5];
    timeout(Duration::from_secs(10), home_sock.read_exact(&mut greeting))
        .await
        .expect("home greeting")
        .unwrap();
    assert_eq!(&greeting, b"ready");
    home_sock.write_all(b"ping").await.unwrap();
    home_sock.shutdown().await.unwrap();
    let mut tail = Vec::new();
    timeout(Duration::from_secs(10), home_sock.read_to_end(&mut tail))
        .await
        .expect("home tail")
        .unwrap();
    assert_eq!(&tail, b"pingdone");

    // 7. Revoking the TCP service immediately blocks both paired nodes (404) and Home commands (PermissionDenied).
    let (status, _, revoke_draft) = send_raw(
        address,
        "POST",
        reviews,
        &owner_headers,
        json!({"operation": "revoke_tcp_service", "service_id": "fixture"})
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
        send_raw(address, "POST", &revoke_confirm, &owner_headers, b"{}").await;
    assert_eq!(status, 200, "{revoke_receipt}");
    assert_eq!(revoke_receipt["data"]["state"], "applied");
    assert_eq!(
        send_raw(
            address,
            "POST",
            OPEN_PATH,
            &consumer_headers,
            open_req.as_bytes(),
        )
        .await
        .0,
        404
    );
    let data_dir = directory.0.clone();
    let revoked_home = tokio::task::spawn_blocking(move || {
        let mut control = relay_socket::connect(&data_dir, Duration::from_secs(10))?;
        let id = ServiceId::parse("fixture").unwrap();
        relay_socket::request_command_tcp_ports(&mut control, 1, &[id])
    })
    .await
    .unwrap();
    assert_eq!(
        revoked_home.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    stop_provider.store(true, Ordering::Release);
    let _ = provider_task.await;
    origin_server.abort();
    let _ = stop.send(());
    let _ = front.await;
}
