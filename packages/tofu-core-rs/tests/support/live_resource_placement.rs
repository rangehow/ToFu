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
    let server = thread::spawn(move || {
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
        assert_eq!(input["workspace"], "Report Project");
        assert_eq!(input["services"]["DB"], "tofu://service/reports");
        serde_json::to_writer(socket, &Ok::<_, FabricError>(response)).unwrap();
    });
    let result = port.run(&call, &CancelToken::new());
    let ToolRun::Finished {
        output,
        is_error: false,
    } = result
    else {
        panic!("{result:?}");
    };
    assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), expected);
    server.join().unwrap();
    drop(port);
    drop(client);
    let _ = db.shutdown();
    fs::remove_dir_all(root).unwrap();
}
