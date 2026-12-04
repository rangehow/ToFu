//! The status route uses the scoped v3 command queue and safe node evidence.

use super::*;
use std::time::Duration;

struct AdapterStore(Arc<Wave7MockStore>);

impl ApiStoragePort for AdapterStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "credential.list" {
            return Ok(
                if payload["owner_user_id"] == 1 && payload["tenant_id"] == "default" {
                    json!([{"id":"adapter-bridge","name":"Adapter","scopes":["agents:bridge"]}])
                } else {
                    json!([])
                },
            );
        }
        self.0.query(operation, payload)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.0.command(operation, payload, id)
    }
}

#[tokio::test]
async fn adapter_status_uses_only_the_current_authorized_egress_binding() {
    let store = Wave7MockStore::new();
    store.records.lock().unwrap().insert(
        ("desktop.node.v1".into(), "1:adapter-node".into()),
        (
            json!({"version":1,"owner":1,"nodeId":"adapter-node","state":"active",
            "credentialId":"adapter-bridge","name":"Paired node","platform":"Linux"}),
            1,
        ),
    );
    store.model_routing.lock().unwrap().insert((1, "default".into()), json!({
        "revision":1,"document":{
            "revision":1,"creators":[],"models":[],"providers":[{"provider_id":"adapter_adapter-"}],
            "provider_accesses":[{"provider_id":"adapter_adapter-","provider_access_id":"access","enabled":true},
                {"provider_id":"adapter_adapter-","provider_access_id":"neighbor-access","enabled":true}],
            "connections":[{"provider_access_id":"access","connection_id":"connection","enabled":true,
                "adapter":{"agent_id":"adapter-node"}},
                {"provider_access_id":"neighbor-access","connection_id":"neighbor-connection","enabled":true,
                 "adapter":{"agent_id":"adapter-neighbor"}}],
            "credentials":[{"provider_access_id":"access","enabled":true,"kind":"api_key",
                "authorization":{"connection_ids":["connection"]}}],
            "offerings":[{"provider_access_id":"access","enabled":true,"offering_id":"offering"},
                {"provider_access_id":"neighbor-access","enabled":true,"offering_id":"neighbor-offering"}],
            "deployments":[{"offering_id":"offering","connection_id":"connection"}],
        }
    }));
    let mut other_tenant = make_principal(1, "tenant-reader", &["capabilities"], false);
    other_tenant.tenant_id = Some("other-tenant".into());
    let mut other_tenant_bridge = make_principal(1, "adapter-bridge", &["agents:bridge"], false);
    other_tenant_bridge.tenant_id = Some("other-tenant".into());
    let tokens = HashMap::from([
        (
            "adapter-reader".into(),
            make_principal(1, "reader", &["capabilities"], false),
        ),
        (
            "adapter-peer".into(),
            make_principal(2, "peer", &["capabilities"], false),
        ),
        (
            "adapter-admin".into(),
            make_principal(1, "admin", &["admin"], true),
        ),
        (
            "adapter-foreign-admin".into(),
            make_principal(2, "foreign-admin", &["admin"], true),
        ),
        ("adapter-tenant".into(), other_tenant),
        (
            "adapter-poll".into(),
            make_principal(1, "adapter-bridge", &["agents:bridge"], false),
        ),
        ("adapter-tenant-poll".into(), other_tenant_bridge),
    ]);
    let scratch = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = NativeRoutes::with_store(Arc::new(AdapterStore(store.clone())));
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let config = Config {
        listen: address,
        upstream: "http://127.0.0.1:1".parse().unwrap(),
        static_root: scratch.path().to_path_buf(),
        index_file: scratch.path().join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(config)
        .unwrap()
        .with_auth(gate)
        .with_native_routes(routes);
    let (shutdown, receiving) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve(listener, host, receiving).await.unwrap();
    });
    let status = move |token: &'static str| async move {
        let header = format!("Bearer {token}");
        send_raw(
            address,
            "GET",
            "/api/v4/adapter/status",
            &[("Authorization", &header)],
            &[],
        )
        .await
    };
    let poll = |token, results: Value| async move {
        let body =
            json!({"agent":{"agent_id":"adapter-node","name":"Live fixture","platform":"Linux",
            "protocol_version":3,"execution_slots":1,"active_command_ids":[],
            "capabilities":{"egress":true}},"results":results,"streams":[]})
            .to_string();
        let (status, _, reply) = send_raw(
            address,
            "POST",
            "/api/desktop/poll",
            &[
                ("X-Bridge-Secret", token),
                ("Content-Type", "application/json"),
            ],
            body.as_bytes(),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        reply["commands"].clone()
    };
    assert_eq!(poll("adapter-poll", json!([])).await, json!([]));
    let unavailable = status("adapter-reader").await;
    assert_eq!(unavailable.0, 200);
    assert_eq!(unavailable.2["data"]["agents"], json!([]));
    store.records.lock().unwrap().insert(
        ("desktop.device_policy.v1".into(), "1".into()),
        (
            json!({"version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
            "ceilings":{"adapter-node":{"write":false,"exec":false,"gui":false,"egress":true,"codex_login":false}}}),
            1,
        ),
    );
    let peer = status("adapter-peer").await;
    assert_eq!(peer.0, 200);
    assert_eq!(peer.2["data"]["agents"], json!([]));
    let tenant = status("adapter-tenant").await;
    assert_eq!(tenant.0, 200);
    assert_eq!(tenant.2["data"]["agents"], json!([]));
    let status_call = tokio::spawn(status("adapter-reader"));
    assert_eq!(poll("adapter-tenant-poll", json!([])).await, json!([]));
    let next_command = || async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let commands = poll("adapter-poll", json!([])).await;
                if let Some(command) = commands.as_array().and_then(|commands| commands.first()) {
                    break command.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("adapter status command reaches the native bound node")
    };
    let command = next_command().await;
    assert_eq!(command["type"], "adapter_status");
    assert_eq!(command["params"], json!({}));
    poll("adapter-poll", json!([{"id":command["id"],"error":null,"result":{
        "installed":true,"running":true,"version":"v1","port":8317,"pid":91,"uptime_s":10,
        "accounts":[{"name":"real-account.json","email":"owner@example.test","provider":"codex",
            "disabled":false,"unavailable":false,"access_token":"private-marker"}],
        "policy":{"port":8317,"desired_version":"v1","auto_update":true,"mgmt_secret":"private-marker"}
    }}])).await;
    let (code, _, response) = status_call.await.unwrap();
    assert_eq!(code, 200, "{response}");
    assert!(!response.to_string().contains("private-marker"));
    let agent = &response["data"]["agents"][0];
    assert_eq!(agent["agent_id"], "adapter-node");
    assert_eq!(agent["online"], true);
    assert_eq!(agent["adapter"]["running"], true);
    assert_eq!(
        agent["adapter"]["accounts"][0]["email"],
        "owner@example.test"
    );
    assert_eq!(agent["adapter"]["provider_counts"]["codex"], 1);
    assert_eq!(agent["adapter"]["provider_ready"], true);
    assert_eq!(agent["adapter"]["model_count"], 1);
    assert_eq!(agent["policy"]["desired_version"], "v1");

    let stop = move |token: &'static str| async move {
        let authorization = format!("Bearer {token}");
        send_raw(
            address,
            "POST",
            "/api/v4/adapter/stop",
            &[
                ("Authorization", &authorization),
                ("Content-Type", "application/json"),
            ],
            br#"{"agent_id":"adapter-node"}"#,
        )
        .await
    };
    assert_eq!(stop("adapter-reader").await.0, 403);
    assert_eq!(stop("adapter-foreign-admin").await.0, 400);
    let stopped = tokio::spawn(stop("adapter-admin"));
    let command = next_command().await;
    assert_eq!(command["type"], "adapter_stop");
    assert_eq!(command["params"], json!({}));
    poll("adapter-poll", json!([{"id":command["id"],"error":null,"result":{
        "installed":true,"running":false,"active":false,"policy":{"port":8317,"mgmt_secret":"private-marker"}
    }}])).await;
    let (code, _, reply) = stopped.await.unwrap();
    assert_eq!(code, 200, "{reply}");
    assert!(!reply.to_string().contains("private-marker"));
    assert_eq!(reply["data"]["running"], false);
    {
        let routing = store.model_routing.lock().unwrap();
        let after = &routing[&(1, "default".into())];
        assert_eq!(after["revision"], 2);
        assert_eq!(
            after["document"]["provider_accesses"],
            json!([
                {"provider_id":"adapter_adapter-","provider_access_id":"neighbor-access","enabled":true}
            ])
        );
        assert_eq!(
            after["document"]["connections"][0]["adapter"]["agent_id"],
            "adapter-neighbor"
        );
        assert_eq!(
            after["document"]["offerings"][0]["offering_id"],
            "neighbor-offering"
        );
        assert_eq!(after["document"]["deployments"], json!([]));
    }

    let revoked_call = tokio::spawn(status("adapter-reader"));
    let command = next_command().await;
    store
        .records
        .lock()
        .unwrap()
        .remove(&("desktop.device_policy.v1".into(), "1".into()));
    poll(
        "adapter-poll",
        json!([{"id":command["id"],"error":null,"result":{
            "installed":true,"running":true,"accounts":[{"name":"before-revocation.json"}]
        }}]),
    )
    .await;
    let (code, _, reply) = revoked_call.await.unwrap();
    assert_eq!(code, 200, "{reply}");
    assert_eq!(reply["data"]["agents"], json!([]));
    let _ = shutdown.send(());
    server.await.unwrap();
}
