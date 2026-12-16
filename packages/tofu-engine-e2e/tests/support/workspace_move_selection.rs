use super::*;
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ToolPort,
    tools::ProductionToolPort,
    types::{ToolCall, ToolRun},
};
use tofu_resource_fabric::{changes, registered};

#[test]
fn resource_change_resolves_a_paired_destination_and_replays_the_original_review() {
    let root = unique_test_dir("workspace-move-selection");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let mut config = json!({
        "home_roots":[{"resource_id":"src","name":"Source","path":"/work/project","filesystem_id":"home-disk"}],
        "native_roots":[{"node_id":"archive-node","root":{
            "resource_id":"archive-root","name":"Archive","path":"/archive/project","filesystem_id":"archive-disk"
        }}],
        "grants":[
            {"id":"src-read","node_id":"home","resource_id":"src","capabilities":["workspace.read"]},
            {"id":"archive-write","node_id":"archive-node","resource_id":"archive-root","capabilities":["workspace.read","workspace.write"]}
        ],
        "workspaces":[{"id":"project","name":"Report Project","bindings":[
            {"alias":"files","node_id":"home","resource_id":"src","mode":"read_only","primary":true}
        ]}]
    });
    let put_config = |value: &Value, version| {
        client
            .command(
                "record.put",
                json!({
                    "namespace":registered::CONFIG_NAMESPACE,"key":OWNER_ID.to_string(),
                    "user_id":OWNER_ID,"value":value,"expected_version":version
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
    };
    put_config(&config, 0);
    client.command("record.put", json!({
        "namespace":"desktop.node.v1","key":format!("{OWNER_ID}:archive-node"),"user_id":OWNER_ID,
        "expected_version":0,"value":{"owner":OWNER_ID,"nodeId":"archive-node","name":"Archive Server","state":"active"}
    }).as_object(), None, None).unwrap();

    let port = ProductionToolPort::new(root.clone(), OWNER_ID, "move-task", None, None)
        .with_storage(client.clone(), "move-conversation")
        .with_resource_tools();
    let request = json!({"operation":"move_workspace","selection":{
        "workspace":"Report Project","destination_node":"Archive Server"
    }});
    let call = ToolCall {
        id: "move-call".into(),
        name: "resource_change".into(),
        arguments: request.to_string(),
    };
    let run = |call: &ToolCall| port.run(call, &CancelToken::new());
    let read_review = |result| {
        let ToolRun::Finished {
            output,
            is_error: false,
        } = result
        else {
            panic!("{result:?}");
        };
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let draft = read_review(run(&call));
    assert_eq!(draft["state"], "awaiting_confirmation");
    assert_eq!(draft["base_revision"], 1);
    assert_eq!(
        draft["preview"]["intent"]["target_resource_id"],
        "archive-root"
    );
    assert_eq!(
        draft["workspace_move_review"]["address"],
        "tofu://workspace/project/files/"
    );
    assert_eq!(
        draft["workspace_move_review"]["source"]["path"],
        "/work/project"
    );
    assert_eq!(
        draft["workspace_move_review"]["destination"]["path"],
        "/archive/project"
    );
    assert!(draft["review_url"]
        .as_str()
        .unwrap()
        .ends_with(draft["id"].as_str().unwrap()));
    let row = client.query("record.get", json!({
        "namespace":changes::NAMESPACE,"key":changes::change_key(OWNER_ID, draft["id"].as_str().unwrap()),
        "user_id":OWNER_ID
    }).as_object(), None, None).unwrap();
    let review_size = row["value"]["workspace_move_review"].to_string().len();
    eprintln!("Named workspace move review: {review_size} compact JSON bytes");

    config["native_roots"][0]["root"]["path"] = json!("/archive/replacement");
    put_config(&config, 1);
    assert_eq!(read_review(run(&call)), draft);
    let mut conflicting = call.clone();
    let mut other_request = request.clone();
    other_request["selection"]["destination_path"] = json!("/archive/replacement");
    conflicting.arguments = other_request.to_string();
    assert!(matches!(
        run(&conflicting),
        ToolRun::Finished { is_error: true, .. }
    ));
    drop(port);
    drop(client);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}
