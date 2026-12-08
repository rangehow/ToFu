use super::*;
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ToolPort,
    tools::ProductionToolPort,
    types::{ToolCall, ToolRun},
};
use tofu_resource_fabric::{changes, registered};

#[test]
fn resource_change_registers_an_advertised_workspace_by_name_and_replays_its_review() {
    let root = unique_test_dir("paired-workspace-selection");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let put = |namespace: &str, key: &str, version, value| {
        client.command("record.put", json!({
            "namespace":namespace,"key":key,"user_id":OWNER_ID,"value":value,"expected_version":version,
        }).as_object(), None, None).unwrap();
    };
    let key = format!("{OWNER_ID}:archive");
    put(
        "desktop.node.v1",
        &key,
        0,
        json!({
            "owner":OWNER_ID,"nodeId":"archive","name":"Archive Server","credentialId":"new-pair","state":"active"
        }),
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let observe = |credential: &str, path: &str, version| {
        put(
            registered::NATIVE_MANIFEST_NAMESPACE,
            &key,
            version,
            json!({
                "credential_id":credential,"received_at_ms":now.as_millis() as i64,
                "manifest":{
                    "schema":"tofu.node-manifest/v1",
                    "protocol":{"bridge_version":1,"features":{"workspace_transfer":1}},
                    "node":{"id":"archive","name":"Archive agent","kind":"server","platform":"linux","architecture":"x86_64"},
                    "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":now.as_secs_f64(),"ttl_seconds":300},
                    "storage":{"roots":[{"id":"archive-reports","name":"Reports","path":path,"access":"read_write","filesystem_id":"archive-volume"}]},
                    "models":[],"services":[],"capabilities":[]
                }
            }),
        );
    };
    observe("old-pair", "/archive/reports", 0);
    let port = ProductionToolPort::new(root.clone(), OWNER_ID, "register-task", None, None)
        .with_storage(client.clone(), "register-conversation")
        .with_resource_tools();
    let call = ToolCall {
        id: "register-call".into(),
        name: "resource_change".into(),
        arguments:
            json!({"operation":"register_workspace","paired_workspace":{"node":"Archive Server"}})
                .to_string(),
    };
    let run = || port.run(&call, &CancelToken::new());
    assert!(matches!(run(), ToolRun::Finished { is_error: true, .. }));
    let config_query = json!({"namespace":registered::CONFIG_NAMESPACE,"key":OWNER_ID.to_string(),"user_id":OWNER_ID});
    assert!(client
        .query("record.get", config_query.as_object(), None, None)
        .unwrap()
        .is_null());

    observe("new-pair", "/archive/reports", 1);
    let review = |result| {
        let ToolRun::Finished {
            output,
            is_error: false,
        } = result
        else {
            panic!("{result:?}");
        };
        assert!(!output.contains("new-pair"));
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let draft = review(run());
    assert_eq!(draft["state"], "awaiting_confirmation");
    let preview = &draft["preview"];
    assert_eq!(preview["node_name"], "Archive Server");
    assert_eq!(preview["intent"]["name"], "Reports");
    assert_eq!(preview["intent"]["workspace_root"], "/archive/reports");
    assert!(preview["intent"]["workspace_write"].is_null());
    assert_eq!(
        preview["intent"]["native"]["filesystem_id"],
        "archive-volume"
    );
    let workspace_id = preview["workspace_id"].as_str().unwrap();
    assert_eq!(
        preview["address"],
        format!("tofu://workspace/{workspace_id}/files/")
    );

    observe("new-pair", "/archive/replacement", 2);
    assert_eq!(review(run()), draft);
    assert!(client
        .query("record.get", config_query.as_object(), None, None)
        .unwrap()
        .is_null());
    let stored = client.query("record.get", json!({
        "namespace":changes::NAMESPACE,"key":changes::change_key(OWNER_ID, draft["id"].as_str().unwrap()),"user_id":OWNER_ID,
    }).as_object(), None, None).unwrap();
    let size = stored["value"]["paired_workspace_review"].to_string().len();
    eprintln!("Named paired workspace review: {size} compact JSON bytes");

    let config = json!({
        "home_roots":[{"resource_id":"reports","name":"Reports","path":"/project/reports"}],
        "grants":[{"id":"reports-read","node_id":"home","resource_id":"reports","capabilities":["workspace.read"]}],
        "workspaces":[{"id":"reports","name":"Reports","bindings":[
            {"alias":"files","node_id":"home","resource_id":"reports","mode":"read_only","primary":true}
        ]}]
    });
    put(
        registered::CONFIG_NAMESPACE,
        &OWNER_ID.to_string(),
        0,
        config.clone(),
    );
    let move_call = ToolCall {
        id: "move-call".into(),
        name: "resource_change".into(),
        arguments: json!({
            "operation":"move_workspace",
            "selection":{"workspace":"Reports","destination_node":"Archive Server","destination_directory":"Reports"}
        }).to_string(),
    };
    observe("old-pair", "/archive/replacement", 3);
    assert!(matches!(
        port.run(&move_call, &CancelToken::new()),
        ToolRun::Finished { is_error: true, .. }
    ));
    observe("new-pair", "/archive/replacement", 4);
    let move_review = review(port.run(&move_call, &CancelToken::new()));
    assert_eq!(
        move_review["workspace_move_review"]["register_destination"],
        true
    );
    assert_eq!(
        move_review["workspace_move_review"]["destination"]["path"],
        "/archive/replacement"
    );
    assert_eq!(
        move_review["workspace_move_review"]["address"],
        "tofu://workspace/reports/files/"
    );
    observe("new-pair", "/archive/later", 5);
    assert_eq!(
        review(port.run(&move_call, &CancelToken::new())),
        move_review
    );
    assert_eq!(
        client
            .query("record.get", config_query.as_object(), None, None)
            .unwrap()["value"],
        config
    );

    let permission = ToolCall {
        id: "execution-call".into(),
        name: "resource_change".into(),
        arguments: json!({"operation":"enable_workspace_execution","workspace":"Reports"})
            .to_string(),
    };
    let request_execution = || port.run(&permission, &CancelToken::new());
    assert!(matches!(
        request_execution(),
        ToolRun::Finished { is_error: true, .. }
    ));
    let mut writable = config;
    writable["workspaces"][0]["bindings"][0]["mode"] = json!("read_write");
    writable["grants"][0]["capabilities"] = json!(["workspace.read", "workspace.write"]);
    put(
        registered::CONFIG_NAMESPACE,
        &OWNER_ID.to_string(),
        1,
        writable.clone(),
    );
    let execution_review = review(request_execution());
    assert_eq!(
        execution_review["preview"]["address"],
        "tofu://workspace/reports/files/"
    );
    assert_eq!(
        execution_review["workspace_execution_review"]["path"],
        "/project/reports"
    );
    let mut changed = writable.clone();
    changed["home_roots"][0]["path"] = json!("/project/later");
    put(
        registered::CONFIG_NAMESPACE,
        &OWNER_ID.to_string(),
        2,
        changed.clone(),
    );
    assert_eq!(review(request_execution()), execution_review);
    assert_eq!(
        client
            .query("record.get", config_query.as_object(), None, None)
            .unwrap()["value"],
        changed
    );

    drop(port);
    drop(client);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}
