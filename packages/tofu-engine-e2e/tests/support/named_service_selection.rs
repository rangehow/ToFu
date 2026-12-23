use super::*;
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ToolPort,
    tools::ProductionToolPort,
    types::{ToolCall, ToolRun},
};
use tofu_resource_fabric::{changes, registered};

#[test]
fn resource_query_reads_the_saved_approval_without_applying_it() {
    let root = unique_test_dir("resource-review-query");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let approved = format!("rch-{}", "a".repeat(32));
    let wrong_owner = format!("rch-{}", "b".repeat(32));
    let intent = json!({
        "operation": "share_public_page", "endpoint": "https://example.test/report",
        "paired_nodes": true,
    });
    for (id, owner) in [(&approved, OWNER_ID), (&wrong_owner, OWNER_ID + 1)] {
        let request = json!({
            "namespace": changes::NAMESPACE, "key": changes::change_key(OWNER_ID, id),
            "user_id": OWNER_ID, "expected_version": 0,
            "value": {
                "owner": owner, "id": id, "base_revision": 3, "intent": intent,
                "settlement": {"state": "applied", "revision": 4, "approver": "operator-private"},
            },
        });
        client
            .command("record.put", request.as_object(), None, None)
            .unwrap();
    }
    let port = ProductionToolPort::new(root, OWNER_ID, "review-task", None, None)
        .with_storage(client.clone(), "review-conversation")
        .with_resource_tools();
    let run = |arguments: Value| {
        port.run(
            &ToolCall {
                id: "read-review".into(),
                name: "resource_query".into(),
                arguments: arguments.to_string(),
            },
            &CancelToken::new(),
        )
    };
    let result = run(json!({"review_id": approved}));
    let ToolRun::Finished {
        output,
        is_error: false,
    } = result
    else {
        panic!("{result:?}");
    };
    assert!(!output.contains("operator-private"));
    let receipt: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(receipt["id"], approved);
    assert_eq!(receipt["evidence"], "saved_resource_review");
    assert_eq!(receipt["state"], "applied");
    assert_eq!(receipt["revision"], 4);
    assert_eq!(receipt["can_confirm"], false);
    assert_eq!(receipt["preview"]["intent"]["endpoint"], intent["endpoint"]);
    for invalid in [
        json!({"review_id": approved, "query": "report"}),
        json!({"review_id": wrong_owner}),
        json!({"review_id": format!("rch-{}", "c".repeat(32))}),
        json!({"review_id": "report"}),
    ] {
        assert!(matches!(
            run(invalid),
            ToolRun::Finished { is_error: true, .. }
        ));
    }
    let config = json!({"namespace": registered::CONFIG_NAMESPACE,
        "key": OWNER_ID.to_string(), "user_id": OWNER_ID});
    assert!(client
        .query("record.get", config.as_object(), None, None)
        .unwrap()
        .is_null());
}

#[test]
fn resource_change_shares_a_named_offer_and_keeps_its_original_review_on_replay() {
    let root = unique_test_dir("named-service-selection");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let key = format!("{OWNER_ID}:archive");
    let put = |namespace: &str, version, value| {
        client.command("record.put", json!({
            "namespace":namespace,"key":key,"user_id":OWNER_ID,"value":value,"expected_version":version
        }).as_object(), None, None).unwrap();
    };
    put(
        "desktop.node.v1",
        0,
        json!({
            "owner":OWNER_ID,"nodeId":"archive","name":"Archive","credentialId":"active-pair","state":"active"
        }),
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let observe = |credential: &str, target: &str, protocol: &str, version| {
        put(
            registered::NATIVE_MANIFEST_NAMESPACE,
            version,
            json!({
                "credential_id":credential, "received_at_ms":now.as_millis() as i64,
                "manifest":{
                    "schema":"tofu.node-manifest/v1",
                    "node":{"id":"archive","name":"Archive","kind":"server","platform":"linux","architecture":"x86_64"},
                    "inventory":{"generation":version+1,"discovery_state":"complete","discovery_source":"native","collected_at":now.as_secs_f64(),"ttl_seconds":300},
                    "network":{"exported_services":[{"service_id":"reports","target":target,"protocol":protocol,"bridge_kind":"service_relay"}]}
                }
            }),
        );
    };
    let http = "http-service:reports:http://archive.test/reports";
    observe("rotated-pair", http, "http", 0);
    let port = ProductionToolPort::new(root.clone(), OWNER_ID, "share-task", None, None)
        .with_storage(client.clone(), "share-conversation")
        .with_resource_tools();
    let run = |call: &str, paired_nodes: bool, protocol: &str| {
        port.run(
            &ToolCall {
                id: call.into(),
                name: "resource_change".into(),
                arguments: json!({"operation":"share_named_service","service_id":"reports","paired_nodes":paired_nodes,
                    "offer":{"node_id":"archive","protocol":protocol}}).to_string(),
            },
            &CancelToken::new(),
        )
    };
    assert!(matches!(
        run("first", false, "http"),
        ToolRun::Finished { is_error: true, .. }
    ));

    let result = |run| {
        let ToolRun::Finished {
            output,
            is_error: false,
        } = run
        else {
            panic!("{run:?}");
        };
        assert!(!output.contains("active-pair"));
        serde_json::from_str::<Value>(&output).unwrap()
    };
    let discover = || {
        result(port.run(
            &ToolCall {
                id: "discover-reports".into(),
                name: "resource_query".into(),
                arguments: json!({"discoveries":true,"query":"Archive"}).to_string(),
            },
            &CancelToken::new(),
        ))
    };
    assert_eq!(discover()["discovered"], json!({}));
    observe("active-pair", http, "http", 1);
    let found = discover();
    assert_eq!(found["evidence"], "paired_node_declarations");
    assert_eq!(
        found["discovered"]["services"],
        json!([{
            "id":"reports", "address":"tofu://service/reports", "reviewable":true,
            "providers":[{"node_id":"archive","protocol":"http"}]
        }])
    );
    assert!(!found.to_string().contains("archive.test"));
    let original = result(run("first", false, "http"));
    let preview = &original["preview"];
    assert_eq!(preview["address"], "tofu://service/reports");
    assert_eq!(preview["intent"]["operation"], "share_http_service");
    assert_eq!(preview["intent"]["endpoint"], "http://archive.test/reports");
    assert!(preview["intent"]["paired_nodes"].is_null());

    observe(
        "active-pair",
        "tcp-service:reports:tcp://archive.test:5432",
        "tcp",
        2,
    );
    assert_eq!(result(run("first", false, "http")), original);
    assert!(matches!(
        run("first", true, "http"),
        ToolRun::Finished { is_error: true, .. }
    ));
    assert!(matches!(
        run("first", false, "tcp"),
        ToolRun::Finished { is_error: true, .. }
    ));
    let fresh = result(run("second", true, "tcp"));
    assert_eq!(fresh["preview"]["intent"]["operation"], "share_tcp_service");
    assert_eq!(
        fresh["preview"]["intent"]["endpoint"],
        "tcp://archive.test:5432"
    );
    assert_eq!(
        fresh["preview"]["intent"]["audience"],
        "home_and_paired_nodes"
    );

    let query = json!({"namespace":registered::CONFIG_NAMESPACE,"key":OWNER_ID.to_string(),"user_id":OWNER_ID});
    assert!(client
        .query("record.get", query.as_object(), None, None)
        .unwrap()
        .is_null());
    let query = json!({
        "namespace":changes::NAMESPACE,
        "key":changes::change_key(OWNER_ID, original["id"].as_str().unwrap()),
        "user_id":OWNER_ID
    });
    let record = client
        .query("record.get", query.as_object(), None, None)
        .unwrap();
    assert_eq!(
        record["value"]["named_service_request"],
        json!({"service_id":"reports","offer":{"node_id":"archive","protocol":"http"}})
    );

    let service = changes::parse_tcp_service(
        &tofu_resource_fabric::ServiceId::parse("reports").unwrap(),
        "tcp://archive-old.test:5432",
    )
    .unwrap();
    let home = tofu_resource_fabric::NodeId::parse("home").unwrap();
    let origin = tofu_resource_fabric::NodeId::parse("old-archive").unwrap();
    let config = changes::share_tcp_service(
        serde_json::Map::new(),
        &service,
        &home,
        [origin],
        tofu_resource_fabric::network::tcp_service::Audience::HomeCommands,
    )
    .unwrap();
    client
        .command(
            "record.put",
            json!({
                "namespace":registered::CONFIG_NAMESPACE, "key":OWNER_ID.to_string(),
                "user_id":OWNER_ID, "value":config, "expected_version":0
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    let move_service = || {
        port.run(&ToolCall {
            id: "move-reports".into(), name: "resource_change".into(),
            arguments: json!({"operation":"move_service","service_id":"tofu://service/reports","destination_node":"Archive"}).to_string(),
        }, &CancelToken::new())
    };
    let planned = result(move_service());
    assert_eq!(planned["preview"]["address"], "tofu://service/reports");
    assert_eq!(
        planned["preview"]["intent"]["operation"],
        "move_named_service"
    );
    assert_eq!(planned["preview"]["intent"]["destination_node"], "archive");
    assert_eq!(
        planned["preview"]["intent"]["endpoint"],
        "tcp://archive.test:5432"
    );
    observe(
        "active-pair",
        "tcp-service:reports:tcp://archive.test:5433",
        "tcp",
        3,
    );
    assert_eq!(result(move_service()), planned);
}
