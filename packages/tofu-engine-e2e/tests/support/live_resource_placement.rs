use super::*;
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::ToolPort,
    tools::{web::HomeResourceEndpoint, ProductionToolPort},
    types::{ToolCall, ToolRun},
};
use tofu_resource_fabric::{error::FabricError, network::relay_socket};

#[test]
fn resource_query_sends_placement_to_the_authenticated_home_without_storage_inference() {
    let root = unique_test_dir("resource-placement");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    let client = db.client();
    let mut port = ProductionToolPort::new(root.clone(), OWNER_ID, "placement-task", None, None)
        .with_storage(client.clone(), "placement-conversation")
        .with_resource_tools();
    let call = ToolCall {
        id: "placement-call".into(),
        name: "resource_query".into(),
        arguments: json!({
            "placement":{
                "workspace":"Report Project","execute":true,
                "services":{"DB":"tofu://service/reports"}
            }
        })
        .to_string(),
    };
    assert!(matches!(
        port.run(&call, &CancelToken::new()),
        ToolRun::Finished { is_error: true, .. }
    ));
    port.web_config.home_resources = Some(HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: OWNER_ID,
    });
    let listener =
        std::os::unix::net::UnixListener::bind_addr(&relay_socket::socket_address(&root).unwrap())
            .unwrap();
    let expected = json!({
        "evidence":"authorized_resource_placement",
        "execution":{"node":"paired","run_command":{
            "cwd":"tofu://workspace/report/files/","services":{"DB":"tofu://service/reports"}
        }}
    });
    let response = expected.clone();
    let mut alternatives = call.clone();
    let mut input: Value = serde_json::from_str(&alternatives.arguments).unwrap();
    input["placement"]
        .as_object_mut()
        .unwrap()
        .remove("workspace");
    input["placement"]["workspace_candidates"] = json!(["Build Project", "Report Project"]);
    input["placement"]["runtimes"] = json!(["git"]);
    alternatives.arguments = input.to_string();
    let mut observe = call.clone();
    let observation = json!({"workspace":"Report Project","dimensions":["compute","storage"]});
    observe.arguments = json!({"observations":observation}).to_string();
    let observed =
        json!({"evidence":"resource_observations","nodes":[{"node_id":"paired","online":true}]});
    let evidence = observed.clone();
    let server = thread::spawn(move || {
        for use_alternatives in [false, true] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut header = [0; 10];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(
                u64::from_be_bytes(header[..8].try_into().unwrap()),
                OWNER_ID
            );
            let size = u16::from_be_bytes(header[8..].try_into().unwrap());
            let mut request = vec![0; size as usize];
            socket.read_exact(&mut request).unwrap();
            assert_eq!(request[0], relay_socket::PLACEMENT_FRAME);
            let input: Value = serde_json::from_slice(&request[1..]).unwrap();
            assert_eq!(input["services"]["DB"], "tofu://service/reports");
            if use_alternatives {
                assert!(input["workspace"].is_null());
                assert_eq!(
                    input["workspace_candidates"],
                    json!(["Build Project", "Report Project"])
                );
                assert_eq!(input["runtimes"], json!(["git"]));
            } else {
                assert_eq!(input["workspace"], "Report Project");
                assert!(input.get("workspace_candidates").is_none());
            }
            serde_json::to_writer(socket, &Ok::<_, FabricError>(&response)).unwrap();
        }
        let (mut socket, _) = listener.accept().unwrap();
        let mut header = [0; 10];
        socket.read_exact(&mut header).unwrap();
        assert_eq!(
            u64::from_be_bytes(header[..8].try_into().unwrap()),
            OWNER_ID
        );
        let mut request = vec![0; usize::from(u16::from_be_bytes(header[8..].try_into().unwrap()))];
        socket.read_exact(&mut request).unwrap();
        assert_eq!(request[0], relay_socket::RESOURCE_OBSERVATION_FRAME);
        assert_eq!(
            serde_json::from_slice::<Value>(&request[1..]).unwrap(),
            observation
        );
        serde_json::to_writer(socket, &Ok::<_, FabricError>(&evidence)).unwrap();
    });
    for (request, expected) in [
        (&call, &expected),
        (&alternatives, &expected),
        (&observe, &observed),
    ] {
        let result = port.run(request, &CancelToken::new());
        let ToolRun::Finished {
            output,
            is_error: false,
        } = result
        else {
            panic!("{result:?}");
        };
        assert_eq!(&serde_json::from_str::<Value>(&output).unwrap(), expected);
    }
    server.join().unwrap();
    drop(port);
    drop(client);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}
