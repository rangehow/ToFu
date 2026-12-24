//! Tests the real native process, paired poll, raw HTTP stream, storage CAS,
//! and rollback against isolated directories.
use super::*;
#[cfg(target_os = "linux")]
use tofu_resource_fabric::{
    network::relay_socket,
    workspace_file::{WorkspaceFileRequest, HARD_READ_MAX_BYTES},
};

fn personal_principal(owner: i64, id: &str, scopes: &[&str]) -> AuthContext {
    let mut principal = make_principal(owner, id, scopes, false);
    principal.tenant_id = None;
    principal
}

#[cfg(target_os = "linux")]
async fn read_fixture_workspace(
    data: &std::path::Path,
    owner: u64,
) -> std::io::Result<tofu_resource_fabric::workspace_file::FilePrefix> {
    let data = data.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let socket = relay_socket::connect(&data, Duration::from_secs(20))?;
        relay_socket::request_workspace_file(
            socket,
            owner,
            &WorkspaceFileRequest {
                uri: "tofu://workspace/fixture-project/files/payload.bin".into(),
                max_bytes: HARD_READ_MAX_BYTES,
            },
        )
    })
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
async fn run_fixture_workspace(
    data: std::path::PathBuf,
    cwd: &str,
    command: &str,
) -> tofu_resource_fabric::workspace_execution::WorkspaceExecReply {
    use tofu_resource_fabric::workspace_execution::WorkspaceExecRequest;
    let request = WorkspaceExecRequest {
        services: Default::default(),
        uri: cwd.into(),
        selection: None,
        workspace_candidates: None,
        home_runtime_path: None,
        runtimes: Default::default(),
        inherit: Default::default(),
        command: command.into(),
        home_only: false,
        timeout_seconds: Some(15.0),
    };
    submit_fixture_workspace(data, request).await
}

#[cfg(target_os = "linux")]
async fn submit_fixture_workspace(
    data: std::path::PathBuf,
    request: tofu_resource_fabric::workspace_execution::WorkspaceExecRequest,
) -> tofu_resource_fabric::workspace_execution::WorkspaceExecReply {
    tokio::task::spawn_blocking(move || {
        let socket = relay_socket::connect(&data, Duration::from_secs(20)).unwrap();
        relay_socket::request_workspace_exec(socket, 1, &request).unwrap()
    })
    .await
    .unwrap()
}
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};

struct FixtureNode(Child);

impl Drop for FixtureNode {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Locate a locally built `tofu-node` binary for the real-binary certification
/// tests: honors `TOFU_TEST_NATIVE_NODE_BINARY` first and otherwise checks the
/// workspace `target/{debug,release}/tofu-node` build outputs.
pub(super) fn resolve_native_node_binary() -> std::ffi::OsString {
    if let Some(explicit) = std::env::var_os("TOFU_TEST_NATIVE_NODE_BINARY") {
        if !explicit.is_empty() {
            return explicit;
        }
    }
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let exe = format!("tofu-node{}", std::env::consts::EXE_SUFFIX);
    for profile in ["debug", "release"] {
        let candidate = workspace.join("target").join(profile).join(&exe);
        if candidate.is_file() {
            return candidate.into_os_string();
        }
    }
    panic!(
        "real tofu-node binary not found; set TOFU_TEST_NATIVE_NODE_BINARY or run `cargo build -p tofu-node`"
    );
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn native_workspace_migration_streams_real_client_bytes_and_rolls_back() {
    exercise_native_workspace_migration(false, false).await;
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn native_workspace_migration_registers_an_advertised_destination_at_cutover() {
    exercise_native_workspace_migration(true, false).await;
}

#[tokio::test]
#[ignore = "real tofu-node binary certification; set TOFU_TEST_NATIVE_NODE_BINARY or build target/{debug,release}/tofu-node and run with --ignored"]
async fn native_workspace_migration_approves_execution_in_the_same_cutover() {
    exercise_native_workspace_migration(true, true).await;
}

async fn exercise_native_workspace_migration(register_on_move: bool, execution_on_move: bool) {
    let binary = resolve_native_node_binary();
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("home-workspace");
    let target = scratch.path().join("native-workspace");
    let data = scratch.path().join("server-data");
    for root in [&source, &target, &data] {
        std::fs::create_dir(root).unwrap();
    }
    let payload: Vec<u8> = (0..3 * 1024 * 1024)
        .map(|position| (position % 251) as u8)
        .collect();
    std::fs::write(source.join("payload.bin"), &payload).unwrap();
    let node_config = scratch.path().join("node.json");
    std::fs::write(
        &node_config,
        json!({
            "agent_id":"fixture-native",
            "share_roots":[{"name":"destination", "path":target, "filesystem_id":"native-volume"}]
        })
        .to_string(),
    )
    .unwrap();

    let store = Wave7MockStore::new();
    {
        let mut records = store.records.lock().unwrap();
        records.insert(
            ("desktop.node.v1".into(), "1:fixture-native".into()),
            (
                json!({
                    "version":1,"owner":1,"nodeId":"fixture-native","state":"active",
                    "credentialId":"fixture-bridge","name":"Native fixture"
                }),
                1,
            ),
        );
        records.insert(
            ("desktop.device_policy.v1".into(), "1".into()),
            (
                json!({
                    "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
                    "ceilings":{"fixture-native":{"write":true,"exec":true,"gui":false,"egress":false,"codex_login":false}}
                }),
                1,
            ),
        );
        records.insert(("resource_fabric_config".into(), "1".into()), (json!({
            "home_roots":[{"resource_id":"home-workspace", "name":"Home", "path":source,"filesystem_id":"home-volume"}],
            "grants":[
                {"id":"home-access","node_id":"home","resource_id":"home-workspace","capabilities":["workspace.read","workspace.search","workspace.write"]}
            ],
            "workspaces":[{"id":"fixture-project","name":"Fixture","bindings":[
                {"alias":"files","node_id":"home","resource_id":"home-workspace","mode":"read_write","primary":true}
            ]}]
        }), 1));
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator {
            tokens: HashMap::from([
                (
                    "fixture-admin-token".into(),
                    personal_principal(1, "fixture-admin", &["admin"]),
                ),
                (
                    "fixture-bridge-token".into(),
                    personal_principal(1, "fixture-bridge", &["agents:bridge"]),
                ),
                (
                    "other-bridge-token".into(),
                    personal_principal(1, "other-bridge", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    ));
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data);
    #[cfg(target_os = "linux")]
    let _relay =
        tofu_front_host::resource_egress::Listener::bind(&data, 1, Arc::clone(&routes), |pid| {
            pid == std::process::id()
        })
        .unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: scratch.path().into(),
        index_file: scratch.path().join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let (shutdown, shutting_down) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = serve(listener, host, shutting_down).await;
    });

    let log_path = scratch.path().join("native-node.log");
    let start_node = || {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        FixtureNode(
            Command::new(&binary)
                .env("TOFU_DESKTOP_CONFIG", &node_config)
                .args([
                    "--server",
                    &format!("http://{address}"),
                    "--bridge-token",
                    "fixture-bridge-token",
                    "--allow-write",
                    "--allow-exec",
                ])
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let mut node = start_node();

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ready = store
                .records
                .lock()
                .unwrap()
                .get(&(
                    "desktop.resource_manifest.v1".into(),
                    "1:fixture-native".into(),
                ))
                .is_some_and(|(record, _)| {
                    record["manifest"]["protocol"]["features"]["workspace_transfer"] == 1
                });
            if ready {
                break;
            }
            assert!(node.0.try_wait().unwrap().is_none(), "Native client exited");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "The native node did not publish a manifest: {}",
            std::fs::read_to_string(&log_path).unwrap()
        )
    });

    let admin = [
        ("Authorization", "Bearer fixture-admin-token"),
        ("Content-Type", "application/json"),
    ];
    let collection = "/api/v4/resources/changes";
    let adopt = json!({
        "operation":"register_workspace", "name":"Project destination",
        "workspace_root": target,
        "workspace_write": true,
        "native":{"node_id":"fixture-native", "root_id":"fixture-native.destination", "filesystem_id":"native-volume"},
    });
    let mut wrong = adopt.clone();
    wrong["workspace_root"] = json!(scratch.path().join("other-share"));
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        wrong.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    assert_eq!(
        send_raw(address, "POST", &confirm, &admin, b"{}").await.0,
        400
    );
    assert!(
        !store.records.lock().unwrap()[&("resource_fabric_config".into(), "1".into())].0
            ["native_roots"]
            .is_array()
    );
    let (_, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
    let offered = &catalog["data"]["resource_center"]["discovered"]["workspaces"][0];
    assert_eq!(offered["node_id"], "fixture-native");
    assert_eq!(offered["directory_id"], "fixture-native.destination");
    assert!(!offered.to_string().contains(target.to_str().unwrap()));
    let adopt = json!({
        "operation":"register_workspace",
        "paired_workspace":{"node":"Native fixture","name":"Project destination","workspace_write":true},
    });
    let mut unknown = adopt.clone();
    unknown["paired_workspace"]["directory"] = json!("/unadvertised");
    let (status, _, _) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        unknown.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 400);
    let mut adopt = adopt;
    adopt["paired_workspace"]["directory_id"] = offered["directory_id"].clone();
    if !register_on_move {
        let (status, _, draft) = send_raw(
            address,
            "POST",
            collection,
            &admin,
            adopt.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let preview = &draft["data"]["preview"];
        assert_eq!(preview["node_name"], "Native fixture");
        let workspace_id = preview["workspace_id"].as_str().unwrap();
        assert_eq!(
            preview["address"],
            format!("tofu://workspace/{workspace_id}/files/")
        );
        assert_eq!(
            preview["intent"]["native"]["filesystem_id"],
            "native-volume"
        );
        assert!(!draft.to_string().contains("fixture-bridge"));
        assert_eq!(
            draft["data"]["preview"]["resource_id"],
            "fixture-native.destination"
        );
        assert_eq!(
            draft["data"]["preview"]["intent"]["workspace_root"],
            target.to_str().unwrap()
        );
        let confirm = format!(
            "{collection}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
        assert_eq!(status, 200, "{receipt}");
        assert_eq!(receipt["data"]["state"], "applied");
        let (_, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
        let center = &catalog["data"]["resource_center"];
        assert!(center["discovered"]["workspaces"].is_null());
        let approved = center["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|workspace| workspace["id"] == workspace_id)
            .unwrap();
        assert_eq!(approved["bindings"][0]["uri"], preview["address"]);
        assert_eq!(approved["bindings"][0]["primary"], true);
        let root = store.records.lock().unwrap()[&("resource_fabric_config".into(), "1".into())].0
            ["native_roots"][0]
            .clone();
        assert_eq!(root["root"]["filesystem_id"], "native-volume");
    }

    let mut request = if register_on_move {
        json!({"operation":"move_workspace","selection":{"workspace":"Fixture","destination_node":"Native fixture"}})
    } else {
        json!({"operation":"move_workspace","workspace_id":"fixture-project","target_resource_id":"fixture-native.destination"})
    };
    let config_key = ("resource_fabric_config".to_owned(), "1".to_owned());
    let confirmation: &[u8] = if execution_on_move {
        br#"{"workspace_exec":true}"#
    } else {
        b"{}"
    };
    if execution_on_move {
        request["selection"]["workspace_exec"] = json!(true);
        let mut records = store.records.lock().unwrap();
        records.get_mut(&config_key).unwrap().0["grants"][0]["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!("workspace.exec"));
    }
    if register_on_move {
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
        let advice = super::tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace_move":request["selection"], "runtimes":["git"],
            }),
        )
        .await
        .unwrap();
        assert_eq!(advice["evidence"], "proposed_workspace_move");
        let mut query = request["selection"].clone();
        query.as_object_mut().unwrap().remove("destination_node");
        query["workspace_exec"] = json!(true);
        let automatic = super::tcp_forward::workspace_placement(
            &data,
            json!({
                "workspace_move":query, "runtimes":["git"],
            }),
        )
        .await
        .unwrap();
        let automatic = &automatic["workspace_move"];
        assert_eq!(automatic["destination"]["node"], "fixture-native");
        assert_eq!(automatic["register_destination"], true);
        assert_eq!(
            automatic["review_request"]["selection"]["workspace_exec"],
            true
        );
        let proposed = &advice["workspace_move"];
        assert_eq!(
            proposed["address"],
            "tofu://workspace/fixture-project/files/"
        );
        assert_eq!(proposed["source"]["node"], "home");
        assert_eq!(proposed["destination"]["node"], "fixture-native");
        assert_eq!(proposed["destination"]["path"], json!(target));
        assert_eq!(proposed["register_destination"], true);
        assert_eq!(proposed["runtimes"]["state"], "available");
        assert_eq!(proposed["execution"]["state"], "approval_required");
        assert!(proposed["execution"].get("review_request").is_none());
        assert!(proposed["execution"].get("run_command").is_none());
        assert!(!target.join("payload.bin").exists());
        assert_eq!(draft_count(), before);
        request = proposed["review_request"].clone();
        assert_eq!(
            request["selection"]["destination_directory"],
            "fixture-native.destination"
        );
        assert_eq!(
            request["selection"].get("workspace_exec"),
            execution_on_move.then_some(&Value::Bool(true))
        );
        let mut stale = request.clone();
        stale["selection"]["placement_digest"] = json!("0".repeat(64));
        let (status, _, rejected) = send_raw(
            address,
            "POST",
            collection,
            &admin,
            stale.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 400, "{rejected}");
        assert!(
            rejected["detail"]
                .as_str()
                .unwrap()
                .contains("changed since preflight"),
            "{rejected}"
        );
        assert_eq!(draft_count(), before);
        eprintln!(
            "Workspace move review request: {} compact JSON bytes",
            request.to_string().len()
        );
        {
            let records = store.records.lock().unwrap();
            let (config, revision) = &records[&config_key];
            assert_eq!(*revision, 1);
            assert!(config["native_roots"].is_null());
        }
        let occupied = target.join("existing.txt");
        std::fs::write(&occupied, b"keep this").unwrap();
        let (status, _, draft) = send_raw(
            address,
            "POST",
            collection,
            &admin,
            request.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{draft}");
        let confirm = format!(
            "{collection}/{}/confirm",
            draft["data"]["id"].as_str().unwrap()
        );
        let (status, _, conflict) = send_raw(address, "POST", &confirm, &admin, confirmation).await;
        assert_eq!(status, 200, "{conflict}");
        assert_eq!(conflict["data"]["state"], "needs_reconciliation");
        assert_eq!(std::fs::read(&occupied).unwrap(), b"keep this");
        assert!(!target.join("payload.bin").exists());
        {
            let records = store.records.lock().unwrap();
            let (config, revision) = &records[&config_key];
            assert_eq!(*revision, 1);
            assert!(config["native_roots"].is_null());
            assert_eq!(config["grants"].as_array().unwrap().len(), 1);
        }
        std::fs::remove_file(occupied).unwrap();
        request["review_origin"] =
            json!({"conversation_id":"fixture-chat","turn_id":"fixture-turn","round":1});
    }
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        request.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let first = draft["data"]["id"].as_str().unwrap();
    if register_on_move {
        let (status, _, reopened) = send_raw(
            address,
            "POST",
            collection,
            &admin,
            request.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 200, "{reopened}");
        assert_eq!(reopened["data"]["id"], first);
    }
    assert!(!target.join("payload.bin").exists());
    #[cfg(target_os = "linux")]
    let original = {
        assert_eq!(
            list_workspace_paths(&data, 1, "tofu://workspace/fixture-project/files/")
                .await
                .unwrap(),
            ["payload.bin"],
        );
        let prefix = read_fixture_workspace(&data, 1).await.unwrap();
        assert_eq!(prefix.total_bytes, payload.len() as u64);
        assert_eq!(prefix.bytes, payload[..HARD_READ_MAX_BYTES]);
        assert!(read_fixture_workspace(&data, 2).await.is_err());
        prefix
    };
    let confirm = format!("{collection}/{first}/confirm");
    if register_on_move {
        let review = &draft["data"]["workspace_move_review"];
        assert_eq!(review["register_destination"], true);
        assert_eq!(review["address"], "tofu://workspace/fixture-project/files/");
        assert_eq!(review["destination"]["path"], json!(target));
        let key = ("resource_fabric.change.v1".to_owned(), format!("1:{first}"));
        if execution_on_move {
            assert_eq!(
                draft["data"]["workspace_execution_review"],
                json!({
                    "node_id":"fixture-native", "path":target, "addresses":["tofu://workspace/fixture-project/files/"]
                })
            );
            let size = store.records.lock().unwrap()[&key].0["workspace_execution_review"]
                .to_string()
                .len();
            eprintln!("Workspace move execution review: {size} compact JSON bytes");
        } else {
            assert!(draft["data"].get("workspace_execution_review").is_none());
        }
        let size = store.records.lock().unwrap()[&key].0["workspace_move_review"]
            .to_string()
            .len();
        eprintln!("Workspace move with advertised destination review: {size} compact JSON bytes");
        let policy = ("desktop.device_policy.v1".to_owned(), "1".to_owned());
        if execution_on_move {
            let (status, _, refusal) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
            assert_eq!(status, 400, "{refusal}");
            assert!(
                refusal["detail"]
                    .as_str()
                    .unwrap()
                    .contains("Confirm the reviewed command execution"),
                "{refusal}"
            );
            assert!(!target.join("payload.bin").exists());
        }
        store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]["fixture-native"]
            ["write"] = json!(false);
        let (status, _, refusal) = send_raw(address, "POST", &confirm, &admin, confirmation).await;
        assert_eq!(status, 400, "{refusal}");
        assert!(!target.join("payload.bin").exists());
        {
            let records = store.records.lock().unwrap();
            let (config, revision) = &records[&config_key];
            assert_eq!(*revision, 1);
            assert!(config["native_roots"].is_null());
            assert_eq!(
                config["workspaces"][0]["bindings"][0]["resource_id"],
                "home-workspace"
            );
        }
        store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]["fixture-native"]
            ["write"] = json!(true);
        if execution_on_move {
            store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]
                ["fixture-native"]["exec"] = json!(false);
            let (status, _, refusal) =
                send_raw(address, "POST", &confirm, &admin, confirmation).await;
            assert_eq!(status, 400, "{refusal}");
            assert!(
                refusal["detail"]
                    .as_str()
                    .unwrap()
                    .contains("does not allow execution"),
                "{refusal}"
            );
            assert!(!target.join("payload.bin").exists());
            assert_eq!(store.records.lock().unwrap()[&config_key].1, 1);
            store.records.lock().unwrap().get_mut(&policy).unwrap().0["ceilings"]
                ["fixture-native"]["exec"] = json!(true);
        }
        store.lose_resource_receipt.store(true, Ordering::SeqCst);
        let (status, _, missing_receipt) =
            send_raw(address, "POST", &confirm, &admin, confirmation).await;
        assert_eq!(status, 503, "{missing_receipt}");
        assert_eq!(std::fs::read(target.join("payload.bin")).unwrap(), payload);
        let records = store.records.lock().unwrap();
        let (config, revision) = &records[&config_key];
        assert_eq!(*revision, 2);
        assert_eq!(config["workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(
            config["workspaces"][0]["bindings"][0]["resource_id"],
            "fixture-native.destination"
        );
        assert_eq!(
            config["native_roots"][0]["root"]["filesystem_id"],
            "native-volume"
        );
        let mut capabilities = vec!["workspace.read", "workspace.search", "workspace.write"];
        if execution_on_move {
            capabilities.insert(0, "workspace.exec");
        }
        assert_eq!(config["grants"][1]["capabilities"], json!(capabilities));
    }
    let (status, _, receipt) = tokio::time::timeout(
        Duration::from_secs(25),
        send_raw(address, "POST", &confirm, &admin, b"{}"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Native transfer timed out: {}",
            std::fs::read_to_string(&log_path).unwrap()
        )
    });
    assert_eq!(
        status,
        200,
        "{receipt}\n{}",
        std::fs::read_to_string(&log_path).unwrap()
    );
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    assert_eq!(
        receipt["data"]["workspace_migration"]["version"]["bytes"],
        payload.len()
    );
    assert_eq!(std::fs::read(target.join("payload.bin")).unwrap(), payload);
    assert_eq!(std::fs::read(source.join("payload.bin")).unwrap(), payload);
    #[cfg(target_os = "linux")]
    {
        std::fs::remove_file(source.join("payload.bin")).unwrap();
        assert_eq!(
            list_workspace_paths(&data, 1, "tofu://workspace/fixture-project/files/")
                .await
                .unwrap(),
            ["payload.bin"],
        );
        assert_eq!(
            read_fixture_workspace(&data, 1)
                .await
                .unwrap_or_else(|error| {
                    panic!("{error}\n{}", std::fs::read_to_string(&log_path).unwrap())
                }),
            original,
        );
        std::fs::write(source.join("payload.bin"), &payload).unwrap();

        {
            use std::io::Write;
            use tofu_resource_fabric::workspace_execution::{
                WorkspaceExecReply, WorkspaceExecRequest,
            };
            let cwd = "tofu://workspace/fixture-project/files/";
            let plan = super::tcp_forward::workspace_placement(
                &data,
                json!({
                    "workspace":cwd, "execute":true, "runtimes":["git"],
                }),
            )
            .await
            .unwrap();
            if execution_on_move {
                assert_eq!(plan["execution"]["run_command"]["cwd"], cwd);
                assert_eq!(plan["execution"]["node"], "fixture-native");
            } else {
                assert_eq!(plan["execution"]["state"], "approval_required");
                assert!(plan["execution"].get("run_command").is_none());
                let request = &plan["execution"]["review_request"];
                let WorkspaceExecReply::Refused {
                    approval: Some(approval),
                    ..
                } = run_fixture_workspace(data.clone(), cwd, "pwd").await
                else {
                    panic!("Expected an execution review after migration.");
                };
                assert_eq!(&approval.refusal()["review_request"], request);
                assert_eq!(
                    request,
                    &json!({"operation":"enable_workspace_execution","workspace":cwd})
                );
                let mut execution_grant = adopt.clone();
                execution_grant["paired_workspace"]["workspace_exec"] = json!(true);
                let (status, _, draft) = send_raw(
                    address,
                    "POST",
                    collection,
                    &admin,
                    execution_grant.to_string().as_bytes(),
                )
                .await;
                assert_eq!(status, 201, "{draft}");
                assert_eq!(draft["data"]["preview"]["intent"]["workspace_exec"], true);
                let addresses = draft["data"]["workspace_execution_review"]["addresses"]
                    .as_array()
                    .unwrap();
                assert!(addresses.contains(&json!(cwd)));
                if register_on_move {
                    assert_eq!(draft["data"]["preview"]["address"], cwd);
                } else {
                    assert!(draft["data"]["preview"]["address"].is_null());
                }
                let (status, _, mut logical) = send_raw(
                    address,
                    "POST",
                    collection,
                    &admin,
                    request.to_string().as_bytes(),
                )
                .await;
                assert_eq!(status, 201, "{logical}");
                assert_eq!(logical["data"]["preview"]["address"], cwd);
                assert_eq!(
                    logical["data"]["preview"]["workspace_id"],
                    "fixture-project"
                );
                assert_eq!(
                    logical["data"]["workspace_execution_review"]["path"],
                    json!(target)
                );
                if register_on_move {
                    store
                        .records
                        .lock()
                        .unwrap()
                        .get_mut(&config_key)
                        .unwrap()
                        .1 += 1;
                    let stale = format!(
                        "{collection}/{}/confirm",
                        logical["data"]["id"].as_str().unwrap()
                    );
                    let (status, _, rejected) =
                        send_raw(address, "POST", &stale, &admin, b"{}").await;
                    assert_eq!(status, 200, "{rejected}");
                    assert_eq!(rejected["data"]["state"], "revision_changed");
                    assert!(matches!(
                        run_fixture_workspace(data.clone(), cwd, "pwd").await,
                        WorkspaceExecReply::Refused {
                            approval: Some(_),
                            ..
                        }
                    ));
                    let (status, _, fresh) = send_raw(
                        address,
                        "POST",
                        collection,
                        &admin,
                        request.to_string().as_bytes(),
                    )
                    .await;
                    assert_eq!(status, 201, "{fresh}");
                    logical = fresh;
                }
                let grant_review = format!(
                    "{collection}/{}/confirm",
                    logical["data"]["id"].as_str().unwrap()
                );
                let (status, _, approved) =
                    send_raw(address, "POST", &grant_review, &admin, b"{}").await;
                assert_eq!(status, 200, "{approved}");
                assert_eq!(approved["data"]["state"], "applied", "{approved}");
                assert_eq!(approved["data"]["preview"]["address"], cwd);
            }
            let result = run_fixture_workspace(data.clone(), cwd, "pwd").await;
            match result {
                WorkspaceExecReply::Finished { node, output, .. } => {
                    assert_eq!(node.as_str(), "fixture-native");
                    assert_eq!(output.exit_code, Some(0));
                    assert_eq!(output.stdout.trim(), target.to_str().unwrap());
                }
                other => panic!("Registered command did not run: {other:?}"),
            }

            use tofu_resource_fabric::workspace::WorkspaceSelector;
            let subdirectory = target.join("tool check");
            std::fs::create_dir(&subdirectory).unwrap();
            let named_request = |runtime: &str, command: &str| WorkspaceExecRequest {
                services: Default::default(),
                uri: String::new(),
                selection: Some(WorkspaceSelector {
                    workspace: "Fixture".into(),
                    path: Some("files/tool check".into()),
                }),
                workspace_candidates: None,
                home_runtime_path: None,
                runtimes: [runtime.into()].into(),
                inherit: Default::default(),
                command: command.into(),
                home_only: false,
                timeout_seconds: Some(15.0),
            };
            let refused = submit_fixture_workspace(
                data.clone(),
                named_request("fixture-toolchain-not-installed", "touch should-not-run"),
            )
            .await;
            assert!(
                matches!(refused, WorkspaceExecReply::Refused { detail, approval: None, .. }
                if detail.contains("fixture-toolchain-not-installed"))
            );
            assert!(!subdirectory.join("should-not-run").exists());
            let named = submit_fixture_workspace(
                data.clone(),
                named_request("git", "pwd && git --version"),
            )
            .await;
            assert!(
                matches!(&named, WorkspaceExecReply::Finished { node, output, .. }
                if node.as_str() == "fixture-native" && output.exit_code == Some(0)
                    && output.stdout.starts_with(subdirectory.to_str().unwrap())
                    && output.stdout.contains("git version ")),
                "{named:?}"
            );
            std::fs::remove_dir(&subdirectory).unwrap();

            let result =
                run_fixture_workspace(data.clone(), cwd, "printf failure >&2; exit 7").await;
            assert!(matches!(result, WorkspaceExecReply::Finished { output, .. }
                if output.exit_code == Some(7) && output.stderr == "failure"));

            std::os::unix::fs::symlink(scratch.path(), target.join("escape")).unwrap();
            let result = run_fixture_workspace(
                data.clone(),
                "tofu://workspace/fixture-project/files/escape/",
                "pwd",
            )
            .await;
            assert!(matches!(result, WorkspaceExecReply::Refused { .. }));
            std::fs::remove_file(target.join("escape")).unwrap();

            let mut socket = relay_socket::connect(&data, Duration::from_secs(20)).unwrap();
            relay_socket::send_workspace_exec(&mut socket, 1, &WorkspaceExecRequest {
                services: Default::default(),
                uri: cwd.into(),
                selection: None,
                workspace_candidates: None,
                home_runtime_path: None,
                runtimes: Default::default(),
                inherit: Default::default(),
                home_only: false,
                command: r#"sh -c 'printf "%s" $$ > entering.pid; mv entering.pid entering; while test ! -e release; do sleep 0.03; done; touch escaped' & wait"#.into(),
                timeout_seconds: Some(15.0),
            }).unwrap();
            let mut control = socket.try_clone().unwrap();
            let running = tokio::task::spawn_blocking(move || {
                relay_socket::receive_workspace_exec(socket).unwrap()
            });
            tokio::time::timeout(Duration::from_secs(10), async {
                while !target.join("entering").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            let child_pid = std::fs::read_to_string(target.join("entering"))
                .unwrap()
                .parse::<u32>()
                .unwrap();
            let direct = json!({"workspaces":[{
                "id":"fixture-project","name":"Fixture","bindings":[
                    {"alias":"files","node_id":"home","resource_id":"home-workspace","mode":"read_write","primary":true}
                ]
            }]});
            let (status, _, refusal) = send_raw(
                address,
                "PUT",
                "/api/v4/devices/fabric/config",
                &admin,
                direct.to_string().as_bytes(),
            )
            .await;
            assert_eq!(status, 409, "{refusal}");
            control
                .write_all(&[relay_socket::WORKSPACE_EXEC_STOP])
                .unwrap();
            let stopped = tokio::time::timeout(Duration::from_secs(10), running)
                .await
                .unwrap()
                .unwrap();
            assert!(
                match &stopped {
                    WorkspaceExecReply::Finished { output, .. } =>
                        output.cancelled && !output.timed_out,
                    WorkspaceExecReply::Stopped { entered } => *entered,
                    _ => false,
                },
                "{stopped:?}"
            );
            assert!(!std::path::Path::new(&format!("/proc/{child_pid}")).exists());
            assert!(
                matches!(run_fixture_workspace(data.clone(), cwd, "pwd").await,
                WorkspaceExecReply::Finished { output, .. } if output.exit_code == Some(0))
            );
            assert!(!target.join("escaped").exists());
            std::fs::remove_file(target.join("entering")).unwrap();
        }

        let asset = "tofu://workspace/fixture-project/files/download.bin";
        verify_workspace_upload(&data, asset, &target.join("download.bin")).await;
        use tofu_resource_fabric::workspace_mutation::{FileMutation, TextEdit};
        let uri = "tofu://workspace/fixture-project/files/notes.txt";
        let text = "before".repeat(16 * 1024);
        assert_eq!(
            mutate_fixture_file(
                &data,
                uri,
                FileMutation::Write {
                    content: text.clone(),
                    append: false,
                    overwrite: false,
                }
            )
            .await
            .unwrap(),
            format!("wrote {} bytes to {uri}", text.len())
        );
        assert!(!source.join("notes.txt").exists());
        assert_eq!(
            std::fs::read_to_string(target.join("notes.txt")).unwrap(),
            text
        );
        store
            .lose_workspace_write_clear
            .store(true, Ordering::SeqCst);
        mutate_fixture_file(
            &data,
            uri,
            FileMutation::Edit {
                edits: vec![TextEdit {
                    target: "before".into(),
                    replacement: "after".into(),
                    replace_all: true,
                }],
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("notes.txt")).unwrap(),
            "after".repeat(16 * 1024)
        );
        let key = (
            "resource_fabric.workspace_write.v1".into(),
            "1:fixture-project:files".into(),
        );
        assert_eq!(
            store.records.lock().unwrap()[&key].0["pending"]["node"],
            "fixture-native"
        );
        drop(node);
        node = start_node();
        read_fixture_workspace(&data, 1).await.unwrap();
        assert!(store.records.lock().unwrap()[&key].0["pending"].is_null());

        // Lose the next Home-side settlement. Rollback must query the
        // original provider even after the caller has its file write receipt.
        store
            .lose_workspace_write_clear
            .store(true, Ordering::SeqCst);
        mutate_fixture_file(
            &data,
            uri,
            FileMutation::Write {
                content: " appended".into(),
                append: true,
                overwrite: false,
            },
        )
        .await
        .unwrap();
        std::fs::remove_file(target.join("notes.txt")).unwrap();
    }

    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        json!({"operation":"rollback_workspace","change_id":first})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let rollback = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    #[cfg(target_os = "linux")]
    {
        let key = (
            "resource_fabric.workspace_write.v1".into(),
            "1:fixture-project:files".into(),
        );
        let original = {
            let mut records = store.records.lock().unwrap();
            let stream = &mut records.get_mut(&key).unwrap().0;
            let saved = stream["pending"]["credential_id"].clone();
            stream["pending"]["credential_id"] = json!("other-bridge");
            saved
        };
        let (status, _, refusal) = send_raw(address, "POST", &rollback, &admin, b"{}").await;
        assert_eq!(status, 503, "{refusal}");
        assert!(
            refusal
                .to_string()
                .contains("previous write is unconfirmed"),
            "{refusal}"
        );
        let direct = json!({"workspaces":[{
            "id":"fixture-project","name":"Fixture","bindings":[
                {"alias":"files","node_id":"home","resource_id":"home-workspace","mode":"read_write","primary":true}
            ]
        }]});
        let (status, _, refusal) = send_raw(
            address,
            "PUT",
            "/api/v4/devices/fabric/config",
            &admin,
            direct.to_string().as_bytes(),
        )
        .await;
        assert_eq!(status, 503, "{refusal}");
        assert!(
            refusal
                .to_string()
                .contains("resource_workspace_write_unsettled"),
            "{refusal}"
        );
        let saved = store.records.lock().unwrap()[&key].0.to_string().len();
        eprintln!("Pending native workspace write metadata: {saved} JSON bytes");
        store.records.lock().unwrap().get_mut(&key).unwrap().0["pending"]["credential_id"] =
            original;
    }
    let (status, _, receipt) = send_raw(address, "POST", &rollback, &admin, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");

    // A second migration exercises the native exporter and the Home stream
    // receiver against a different mounted destination.
    let replacement = scratch.path().join("from-native");
    {
        let mut records = store.records.lock().unwrap();
        let (config, rev) = records
            .get_mut(&("resource_fabric_config".into(), "1".into()))
            .unwrap();
        config["workspaces"][0]["bindings"][0]["node_id"] = json!("fixture-native");
        config["workspaces"][0]["bindings"][0]["resource_id"] = json!("fixture-native.destination");
        config["home_roots"].as_array_mut().unwrap().push(json!({
            "resource_id":"new-volume","name":"New volume","path":replacement,"filesystem_id":"other-volume"
        }));
        config["grants"].as_array_mut().unwrap().push(json!({
            "id":"new-grant","node_id":"home","resource_id":"new-volume","capabilities":["workspace.read","workspace.write"]
        }));
        *rev += 1;
    }
    let (status, _, draft) = send_raw(address, "POST", collection, &admin, br#"{
        "operation":"move_workspace", "workspace_id":"fixture-project", "target_resource_id":"new-volume"
    }"#).await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = tokio::time::timeout(
        Duration::from_secs(25),
        send_raw(address, "POST", &confirm, &admin, b"{}"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Native export timed out: {}",
            std::fs::read_to_string(&log_path).unwrap()
        )
    });
    assert_eq!(
        status,
        200,
        "{receipt}\n{}",
        std::fs::read_to_string(&log_path).unwrap()
    );
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    assert_eq!(
        std::fs::read(replacement.join("payload.bin")).unwrap(),
        payload
    );

    drop(node);
    let _ = shutdown.send(());
    let _ = server.await;
}

/// Hermetic non-ignored protocol test exercising the full `FrontHost` <->
/// `desktop_domain` native workspace wire path (`/api/desktop/poll`,
/// `tofu.node-manifest/v1`, `/api/desktop/workspace-stream/{id}` GET + PUT,
/// `register_workspace`, `move_workspace` import/export, and local relay
/// `workspace_list` / `workspace_read`) using an in-process mock paired node.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn hermetic_mock_node_workspace_migration_read_and_export() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Empty, Full};
    use hyper_util::rt::TokioIo;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_resource_fabric::{
        migration::{export_tree, import_tree, list_directory, read_file_prefix, tree_version},
        native_workspace::{
            NativeWorkspaceCommand, NativeWorkspaceList, NativeWorkspaceRead, EXPORT, FEATURE,
            IMPORT, LIST, LIST_FEATURE, READ, READ_FEATURE, STREAM_PREFIX, VERSION,
        },
    };

    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("home-workspace");
    let target = scratch.path().join("native-workspace");
    let returned = scratch.path().join("returned-home-workspace");
    let data = scratch.path().join("server-data");
    for root in [&source, &target, &data] {
        std::fs::create_dir(root).unwrap();
    }
    let payload: Vec<u8> = (0..128 * 1024)
        .map(|position| (position % 251) as u8)
        .collect();
    std::fs::write(source.join("payload.bin"), &payload).unwrap();

    let store = Wave7MockStore::new();
    {
        let mut records = store.records.lock().unwrap();
        records.insert(
            ("desktop.node.v1".into(), "1:fixture-native".into()),
            (
                json!({
                    "version":1,"owner":1,"nodeId":"fixture-native","state":"active",
                    "credentialId":"fixture-bridge","name":"Native fixture"
                }),
                1,
            ),
        );
        records.insert(
            ("desktop.device_policy.v1".into(), "1".into()),
            (
                json!({
                    "version":1,"owner":1,"defaults":{"computer":null,"server":null,"browser":null},
                    "ceilings":{"fixture-native":{"write":true,"exec":false,"gui":false,"egress":false,"codex_login":false}}
                }),
                1,
            ),
        );
        records.insert(
            ("resource_fabric_config".into(), "1".into()),
            (
                json!({
                    "home_roots":[
                        {"resource_id":"home-workspace","name":"Home","path":source,"filesystem_id":"home-volume"},
                        {"resource_id":"returned-volume","name":"Returned","path":returned,"filesystem_id":"returned-volume"}
                    ],
                    "grants":[
                        {"id":"home-access","node_id":"home","resource_id":"home-workspace","capabilities":["workspace.read","workspace.search","workspace.write"]},
                        {"id":"returned-access","node_id":"home","resource_id":"returned-volume","capabilities":["workspace.read","workspace.search","workspace.write"]}
                    ],
                    "workspaces":[{"id":"fixture-project","name":"Fixture","bindings":[
                        {"alias":"files","node_id":"home","resource_id":"home-workspace","mode":"read_write","primary":true}
                    ]}]
                }),
                1,
            ),
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(TestValidator {
            tokens: HashMap::from([
                (
                    "fixture-admin-token".into(),
                    personal_principal(1, "fixture-admin", &["admin"]),
                ),
                (
                    "fixture-bridge-token".into(),
                    personal_principal(1, "fixture-bridge", &["agents:bridge"]),
                ),
                (
                    "other-bridge-token".into(),
                    personal_principal(1, "other-bridge", &["agents:bridge"]),
                ),
            ]),
        }),
        AuthMode::MultiUser,
        false,
    ));
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data);
    let _relay =
        tofu_front_host::resource_egress::Listener::bind(&data, 1, Arc::clone(&routes), |pid| {
            pid == std::process::id()
        })
        .unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: scratch.path().into(),
        index_file: scratch.path().join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let (shutdown, shutting_down) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let _ = serve(listener, host, shutting_down).await;
    });

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let bridge_headers = [
        ("X-Bridge-Secret", "fixture-bridge-token"),
        ("Content-Type", "application/json"),
    ];
    let initial_agent = json!({
        "agent_id": "fixture-native",
        "protocol_version": 3,
        "execution_slots": 0,
        "active_command_ids": [],
        "protocol_features": {
            "resource_manifest": 1,
            (FEATURE): 1,
            (READ_FEATURE): 1,
            (LIST_FEATURE): 1,
        },
        "capabilities": { "write": true, "exec": false },
        "manifest": {
            "schema": "tofu.node-manifest/v1",
            "node": {
                "id": "fixture-native",
                "name": "Native fixture",
                "kind": "server",
                "platform": "linux",
                "architecture": "x86_64",
                "boot_id": "mock-boot-1",
            },
            "protocol": {
                "bridge_version": 1,
                "features": { "resource_manifest": 1, "workspace_transfer": 1 },
            },
            "inventory": {
                "generation": 1,
                "discovery_state": "complete",
                "discovery_source": "native",
                "collected_at": now,
                "ttl_seconds": 300,
            },
            "storage": {
                "roots": [{
                    "id": "fixture-native.destination",
                    "name": "destination",
                    "path": target,
                    "access": "read_write",
                    "filesystem_id": "native-volume",
                }]
            }
        }
    });
    let poll_body = json!({"agent": initial_agent, "results": [], "streams": []});
    let (status, _, first_poll) = send_raw(
        address,
        "POST",
        "/api/desktop/poll",
        &bridge_headers,
        poll_body.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{first_poll}");
    assert_eq!(
        first_poll["manifest_resync_required"], false,
        "{first_poll}"
    );

    let admin = [
        ("Authorization", "Bearer fixture-admin-token"),
        ("Content-Type", "application/json"),
    ];
    let collection = "/api/v4/resources/changes";

    // 1. Discovery surfaces the advertised root without leaking host path.
    let (status, _, catalog) = send_raw(address, "GET", "/api/v4/resources", &admin, b"").await;
    assert_eq!(status, 200, "{catalog}");
    let offered = &catalog["data"]["resource_center"]["discovered"]["workspaces"][0];
    assert_eq!(offered["node_id"], "fixture-native");
    assert_eq!(offered["directory_id"], "fixture-native.destination");
    assert!(!offered.to_string().contains(target.to_str().unwrap()));

    // 2. Registering an unadvertised path fails closed with 400.
    let bad_adopt = json!({
        "operation": "register_workspace",
        "name": "Wrong destination",
        "workspace_root": scratch.path().join("other-share"),
        "workspace_write": true,
        "native": {
            "node_id": "fixture-native",
            "root_id": "fixture-native.destination",
            "filesystem_id": "native-volume",
        }
    });
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        bad_adopt.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let bad_confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    assert_eq!(
        send_raw(address, "POST", &bad_confirm, &admin, b"{}")
            .await
            .0,
        400
    );

    // 3. Register the advertised native workspace root cleanly.
    let adopt = json!({
        "operation": "register_workspace",
        "paired_workspace": {
            "node": "Native fixture",
            "directory_id": "fixture-native.destination",
            "name": "Project destination",
            "workspace_write": true,
        }
    });
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        adopt.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = send_raw(address, "POST", &confirm, &admin, b"{}").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied");

    // 4. Unauthorized stream endpoint probes fail closed (401 without secret, 404 with wrong bridge).
    let fake_stream = format!("{STREAM_PREFIX}00000000000000000000000000000000");
    assert_eq!(
        send_raw(address, "GET", &fake_stream, &[], b"").await.0,
        401
    );
    assert_eq!(
        send_raw(
            address,
            "GET",
            &fake_stream,
            &[("X-Bridge-Secret", "other-bridge-token")],
            b"",
        )
        .await
        .0,
        404
    );

    // 5. Start in-process mock paired node worker handling VERSION, IMPORT, LIST, READ, EXPORT.
    let stop_node = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_node);
    let worker_target = target.clone();
    let seen_commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let worker_seen = Arc::clone(&seen_commands);
    let mock_node = tokio::spawn(async move {
        let mut steady_agent = initial_agent;
        steady_agent.as_object_mut().unwrap().remove("manifest");
        let mut pending_results: Vec<Value> = Vec::new();
        while !worker_stop.load(Ordering::Acquire) {
            let results = std::mem::take(&mut pending_results);
            let body = json!({"agent": steady_agent, "results": results, "streams": []});
            let (status, _, reply) = send_raw(
                address,
                "POST",
                "/api/desktop/poll",
                &[
                    ("X-Bridge-Secret", "fixture-bridge-token"),
                    ("Content-Type", "application/json"),
                ],
                body.to_string().as_bytes(),
            )
            .await;
            assert_eq!(status, 200, "{reply}");
            let commands = reply["commands"].as_array().cloned().unwrap_or_default();
            if commands.is_empty() {
                tokio::task::yield_now().await;
                continue;
            }
            for cmd in commands {
                let id = cmd["id"].as_str().unwrap().to_owned();
                let kind = cmd["type"].as_str().unwrap().to_owned();
                worker_seen.lock().unwrap().push(kind.clone());
                let params = cmd["params"].clone();
                let result = match kind.as_str() {
                    VERSION => {
                        let _parsed: NativeWorkspaceCommand =
                            serde_json::from_value(params).unwrap();
                        if !worker_target.exists() {
                            json!({"missing": true})
                        } else {
                            let ver = tree_version(&worker_target).unwrap();
                            json!({"version": ver})
                        }
                    }
                    IMPORT => {
                        let parsed: NativeWorkspaceCommand =
                            serde_json::from_value(params).unwrap();
                        let expected = parsed.expected.expect("import expected version");
                        let stream = TcpStream::connect(address).await.unwrap();
                        let (mut sender, conn) =
                            hyper::client::conn::http1::handshake(TokioIo::new(stream))
                                .await
                                .unwrap();
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        let req = http::Request::builder()
                            .method(Method::GET)
                            .uri(format!("{STREAM_PREFIX}{id}"))
                            .header("Host", "localhost")
                            .header("X-Bridge-Secret", "fixture-bridge-token")
                            .body(Empty::<Bytes>::new())
                            .unwrap();
                        let resp = sender.send_request(req).await.unwrap();
                        assert_eq!(resp.status(), StatusCode::OK);
                        let raw = resp.into_body().collect().await.unwrap().to_bytes();
                        let target_for_import = worker_target.clone();
                        let ver = tokio::task::spawn_blocking(move || {
                            import_tree(&target_for_import, &expected, std::io::Cursor::new(raw))
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        json!({"version": ver})
                    }
                    EXPORT => {
                        let parsed: NativeWorkspaceCommand =
                            serde_json::from_value(params).unwrap();
                        let expected = parsed.expected.expect("export expected version");
                        let target_for_export = worker_target.clone();
                        let expected_clone = expected.clone();
                        let raw = tokio::task::spawn_blocking(move || {
                            let mut buf = Vec::new();
                            export_tree(&target_for_export, &expected_clone, &mut buf)?;
                            Ok::<_, std::io::Error>(buf)
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        let stream = TcpStream::connect(address).await.unwrap();
                        let (mut sender, conn) =
                            hyper::client::conn::http1::handshake(TokioIo::new(stream))
                                .await
                                .unwrap();
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        let req = http::Request::builder()
                            .method(Method::PUT)
                            .uri(format!("{STREAM_PREFIX}{id}"))
                            .header("Host", "localhost")
                            .header("X-Bridge-Secret", "fixture-bridge-token")
                            .body(Full::new(Bytes::from(raw)))
                            .unwrap();
                        let resp = sender.send_request(req).await.unwrap();
                        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
                        json!({"version": expected})
                    }
                    LIST => {
                        let parsed: NativeWorkspaceList = serde_json::from_value(params).unwrap();
                        let target_for_list = worker_target.clone();
                        let prefix = tokio::task::spawn_blocking(move || {
                            list_directory(&target_for_list, &parsed.directory)
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        let mut encoded = prefix.header().to_vec();
                        encoded.extend_from_slice(&prefix.bytes);
                        let stream = TcpStream::connect(address).await.unwrap();
                        let (mut sender, conn) =
                            hyper::client::conn::http1::handshake(TokioIo::new(stream))
                                .await
                                .unwrap();
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        let req = http::Request::builder()
                            .method(Method::PUT)
                            .uri(format!("{STREAM_PREFIX}{id}"))
                            .header("Host", "localhost")
                            .header("X-Bridge-Secret", "fixture-bridge-token")
                            .body(Full::new(Bytes::from(encoded)))
                            .unwrap();
                        let resp = sender.send_request(req).await.unwrap();
                        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
                        json!({"read": true})
                    }
                    READ => {
                        let parsed: NativeWorkspaceRead = serde_json::from_value(params).unwrap();
                        let target_for_read = worker_target.clone();
                        let prefix = tokio::task::spawn_blocking(move || {
                            read_file_prefix(&target_for_read, &parsed.file)
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        let mut encoded = prefix.header().to_vec();
                        encoded.extend_from_slice(&prefix.bytes);
                        let stream = TcpStream::connect(address).await.unwrap();
                        let (mut sender, conn) =
                            hyper::client::conn::http1::handshake(TokioIo::new(stream))
                                .await
                                .unwrap();
                        tokio::spawn(async move {
                            let _ = conn.await;
                        });
                        let req = http::Request::builder()
                            .method(Method::PUT)
                            .uri(format!("{STREAM_PREFIX}{id}"))
                            .header("Host", "localhost")
                            .header("X-Bridge-Secret", "fixture-bridge-token")
                            .body(Full::new(Bytes::from(encoded)))
                            .unwrap();
                        let resp = sender.send_request(req).await.unwrap();
                        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
                        json!({"read": true})
                    }
                    other => panic!("unexpected mock node command {other}"),
                };
                pending_results.push(json!({"id": id, "error": null, "result": result}));
            }
        }
    });

    // 6. Migrate workspace Home -> Mock Paired Node (exercises VERSION + IMPORT stream GET).
    let move_to_node = json!({
        "operation": "move_workspace",
        "workspace_id": "fixture-project",
        "target_resource_id": "fixture-native.destination",
    });
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        move_to_node.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = tokio::time::timeout(
        Duration::from_secs(10),
        send_raw(address, "POST", &confirm, &admin, b"{}"),
    )
    .await
    .expect("mock node import timed out");
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    assert_eq!(
        receipt["data"]["workspace_migration"]["version"]["bytes"],
        payload.len()
    );
    assert_eq!(std::fs::read(target.join("payload.bin")).unwrap(), payload);

    // 7. Remove Home copy and verify LIST + READ route over the paired stream & reject foreign owner.
    std::fs::remove_file(source.join("payload.bin")).unwrap();
    assert_eq!(
        list_workspace_paths(&data, 1, "tofu://workspace/fixture-project/files/")
            .await
            .unwrap(),
        ["payload.bin"]
    );
    let prefix = read_fixture_workspace(&data, 1).await.unwrap();
    assert_eq!(prefix.total_bytes, payload.len() as u64);
    assert_eq!(prefix.bytes, payload);
    assert!(read_fixture_workspace(&data, 2).await.is_err());

    // 8. Migrate workspace Mock Paired Node -> Returned Home root (exercises EXPORT stream PUT).
    let move_back = json!({
        "operation": "move_workspace",
        "workspace_id": "fixture-project",
        "target_resource_id": "returned-volume",
    });
    let (status, _, draft) = send_raw(
        address,
        "POST",
        collection,
        &admin,
        move_back.to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 201, "{draft}");
    let confirm = format!(
        "{collection}/{}/confirm",
        draft["data"]["id"].as_str().unwrap()
    );
    let (status, _, receipt) = tokio::time::timeout(
        Duration::from_secs(10),
        send_raw(address, "POST", &confirm, &admin, b"{}"),
    )
    .await
    .expect("mock node export timed out");
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["data"]["state"], "applied", "{receipt}");
    assert_eq!(
        std::fs::read(returned.join("payload.bin")).unwrap(),
        payload
    );

    let cmds = seen_commands.lock().unwrap().clone();
    assert!(cmds.iter().any(|c| c == VERSION), "cmds={cmds:?}");
    assert!(cmds.iter().any(|c| c == IMPORT), "cmds={cmds:?}");
    assert!(cmds.iter().any(|c| c == LIST), "cmds={cmds:?}");
    assert!(cmds.iter().any(|c| c == READ), "cmds={cmds:?}");
    assert!(cmds.iter().any(|c| c == EXPORT), "cmds={cmds:?}");

    stop_node.store(true, Ordering::Release);
    let _ = mock_node.await;
    let _ = shutdown.send(());
    let _ = server.await;
}
