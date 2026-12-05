//! Browser and device reads must use the same authenticated v3 poll binding.

use super::*;

struct PresenceStore {
    parent: Arc<Wave7MockStore>,
    credentials: Mutex<HashMap<(i64, String), Vec<Value>>>,
}

impl ApiStoragePort for PresenceStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "credential.list" {
            let owner = payload["owner_user_id"].as_i64().unwrap();
            let tenant = payload["tenant_id"].as_str().unwrap();
            return Ok(json!(self
                .credentials
                .lock()
                .unwrap()
                .get(&(owner, tenant.to_owned()))
                .cloned()
                .unwrap_or_default()));
        }
        self.parent.query(operation, payload)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.parent.command(operation, payload, id)
    }
}

fn credential(id: &str) -> Value {
    json!({"id":id,"name":id,"created_at":1,"scopes":["agents:bridge"],"secret":"fixture-private"})
}

pub(super) fn with_bridge_credentials(
    parent: Arc<Wave7MockStore>,
    owner: i64,
    tenant: &str,
    ids: &[&str],
) -> Arc<dyn ApiStoragePort> {
    Arc::new(PresenceStore {
        parent,
        credentials: Mutex::new(HashMap::from([(
            (owner, tenant.into()),
            ids.iter().map(|id| credential(id)).collect(),
        )])),
    })
}

impl PresenceStore {
    fn bind(&self, owner: i64, tenant: &str, credential_id: &str) {
        self.credentials
            .lock()
            .unwrap()
            .insert((owner, tenant.into()), vec![credential(credential_id)]);
        self.parent.records.lock().unwrap().insert(
            ("desktop.node.v1".into(), format!("{owner}:home-node")),
            (
                json!({"version":1,"owner":owner,"nodeId":"home-node","state":"active",
                "credentialId":credential_id,"name":"Home node","platform":"Linux"}),
                1,
            ),
        );
    }
}

#[tokio::test]
async fn desktop_presence_is_shared_without_crossing_tenant_owner_or_rotated_credential() {
    let store = Arc::new(PresenceStore {
        parent: Wave7MockStore::new(),
        credentials: Mutex::new(HashMap::new()),
    });
    store.bind(1, "alpha", "bridge-original");
    store.bind(2, "alpha", "bridge-neighbor");
    let principal = |owner, tenant: &str, key, scopes: &[&str]| {
        let mut principal = make_principal(owner, key, scopes, false);
        principal.tenant_id = Some(tenant.into());
        principal
    };
    let tokens = HashMap::from([
        (
            "alpha-reader".into(),
            principal(1, "alpha", "reader", &["admin"]),
        ),
        (
            "beta-reader".into(),
            principal(1, "beta", "reader", &["admin"]),
        ),
        (
            "neighbor-reader".into(),
            principal(2, "alpha", "reader", &["admin"]),
        ),
        (
            "old-poll".into(),
            principal(1, "alpha", "bridge-original", &["agents:bridge"]),
        ),
        (
            "new-poll".into(),
            principal(1, "alpha", "bridge-new", &["agents:bridge"]),
        ),
    ]);
    let scratch = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = NativeRoutes::with_store(store.clone());
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let cfg = Config {
        listen: address,
        upstream: "http://127.0.0.1:1".parse().unwrap(),
        static_root: scratch.path().to_path_buf(),
        index_file: scratch.path().join("index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let host = FrontHost::new(cfg)
        .unwrap()
        .with_auth(gate)
        .with_native_routes(routes);
    let (shutdown, receiving) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        serve(listener, host, receiving).await.unwrap();
    });
    let read = |endpoint, token| async move {
        let header = format!("Bearer {token}");
        let (status, _, reply) =
            send_raw(address, "GET", endpoint, &[("Authorization", &header)], &[]).await;
        assert_eq!(status, 200, "{reply}");
        assert!(!reply.to_string().contains("fixture-private"));
        reply["data"].clone()
    };
    let poll = |token, name| async move {
        let body = json!({"agent":{"agent_id":"home-node","name":name,"version":"1.2.3",
            "protocol_version":3,"execution_slots":0,"active_command_ids":[]},
            "results":[],"streams":[]})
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
        assert_eq!(reply["protocol_version"], 3);
    };
    let initial = read("/api/v4/desktop/status", "alpha-reader").await;
    assert_eq!(initial["connected"], false);
    assert_eq!(initial["nodes"][0]["online"], false);
    poll("old-poll", "First instance").await;
    let active = read("/api/v4/desktop/status", "alpha-reader").await;
    assert_eq!(active["connected"], true, "{active}");
    assert_eq!(active["setup_state"], "connected");
    assert_eq!(active["nodes"][0]["online"], true);
    assert_eq!(active["nodes"][0]["version"], "1.2.3");
    assert_eq!(active["agents"][0]["agent_id"], "home-node");
    assert_eq!(active["agents"][0]["name"], "First instance");
    assert_eq!(active["last_poll"], active["agents"][0]["last_seen"]);
    assert!(active["secondsAgo"].as_f64().is_some_and(|age| age >= 0.0));
    assert_eq!(
        active["nodes"],
        read("/api/v4/desktop/nodes", "alpha-reader").await["nodes"]
    );
    assert_eq!(
        active["agents"],
        read("/api/v4/desktop/devices", "alpha-reader").await["agents"]
    );

    let foreign = read("/api/v4/desktop/status", "beta-reader").await;
    assert_eq!(foreign["connected"], false);
    assert_eq!(foreign["agents"], json!([]));
    assert_eq!(foreign["nodes"], json!([]));
    assert_eq!(foreign["last_poll"].as_f64(), Some(0.0));
    let neighbor = read("/api/v4/desktop/status", "neighbor-reader").await;
    assert_eq!(neighbor["connected"], false);
    assert_eq!(neighbor["nodes"][0]["credential"]["id"], "bridge-neighbor");
    assert_eq!(neighbor["agents"], json!([]));

    store.bind(1, "alpha", "bridge-new");
    let rotated = read("/api/v4/desktop/status", "alpha-reader").await;
    assert_eq!(rotated["connected"], false);
    assert_eq!(rotated["setup_state"], "pair");
    assert_eq!(rotated["agents"], json!([]));
    assert!(rotated["secondsAgo"].is_null());
    assert_eq!(rotated["nodes"][0]["credential"]["id"], "bridge-new");
    poll("old-poll", "Obsolete instance").await;
    let obsolete = read("/api/v4/desktop/status", "alpha-reader").await;
    assert_eq!(obsolete["connected"], false);
    assert_eq!(obsolete["agents"], json!([]));
    poll("new-poll", "Replacement instance").await;
    let rebound = read("/api/v4/desktop/status", "alpha-reader").await;
    assert_eq!(rebound["connected"], true);
    assert_eq!(rebound["agents"].as_array().unwrap().len(), 1);
    assert_eq!(rebound["agents"][0]["name"], "Replacement instance");
    let _ = shutdown.send(());
    server.await.unwrap();
}
