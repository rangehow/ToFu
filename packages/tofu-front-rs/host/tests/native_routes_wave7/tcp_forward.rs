use super::{
    make_principal, new_temp_dir, send_raw, serve, AuthGate, AuthMode, Config, FrontHost, HashMap,
    NativeRoutes, TestValidator, Wave7MockStore,
};
use serde_json::json;
use std::{process::Stdio, sync::Arc, time::Duration};
use tofu_resource_fabric::network::tcp_service::OPEN_PATH;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::timeout,
};

#[tokio::test]
#[ignore = "set TOFU_TEST_NATIVE_NODE_BINARY to a locally built tofu-node"]
async fn paired_and_home_tcp_forward_preserve_duplex_access_and_revocation() {
    let binary = std::env::var_os("TOFU_TEST_NATIVE_NODE_BINARY").unwrap();
    let directory = new_temp_dir("paired-tcp");
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", origin.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = origin.accept().await {
            tokio::spawn(async move {
                // The service speaks before the consumer sends anything.
                if socket.write_all(b"ready").await.is_err() {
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
    let store = Wave7MockStore::new();
    for (node, key) in [
        ("tcp-provider", "provider-key"),
        ("tcp-consumer", "consumer-key"),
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
            "ceilings":{"tcp-provider":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false}}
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
    let routes = NativeRoutes::with_store(store.clone());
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

    let provider_config = directory.0.join("provider.json");
    std::fs::write(
        &provider_config,
        json!({"agent_id":"tcp-provider"}).to_string(),
    )
    .unwrap();
    let offer = Command::new(&binary)
        .args(["config", "share-tcp", "fixture", &endpoint, "--json"])
        .env("TOFU_DESKTOP_CONFIG", &provider_config)
        .output()
        .await
        .unwrap();
    assert!(
        offer.status.success(),
        "{}",
        String::from_utf8_lossy(&offer.stderr)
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
    let share = json!({"operation":"share_tcp_service","endpoint":endpoint,
        "service_id":"fixture","audience":"home_and_paired_nodes"});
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
        draft["data"]["preview"]["intent"]["audience"],
        "home_and_paired_nodes"
    );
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
        "attachments":[{"id":"fixture-home","label":"Fixture","url":home,"state":"active","secret":"tcp-consumer-token"}]
    }).to_string()).unwrap();
    let consumer_log_path = directory.0.join("consumer.log");
    let mut consumer = Command::new(&binary)
        .args(["forward", "tofu://service/fixture"])
        .env("TOFU_DESKTOP_CONFIG", consumer_config)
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
    let exchange = |destination, data: &'static [u8; 4]| async move {
        let mut socket = TcpStream::connect(destination).await.unwrap();
        let mut ready = [0; 5];
        socket.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"ready");
        socket.write_all(data).await.unwrap();
        let mut reply = [0; 4];
        socket.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, data);
        socket
    };
    let mut first = timeout(Duration::from_secs(15), exchange(local, b"ping"))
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

    let mut active = timeout(Duration::from_secs(15), exchange(local, b"keep"))
        .await
        .unwrap();
    let (closed_control, closed_local) = home_binding().await.unwrap().unwrap();
    let mut closed_stream = timeout(Duration::from_secs(15), exchange(closed_local, b"keep"))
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
    let mut home_active = timeout(Duration::from_secs(15), exchange(home_local, b"keep"))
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
    consumer.kill().await.unwrap();
    provider.kill().await.unwrap();
    stop.send(()).unwrap();
    front.await.unwrap();
    server.abort();
}
