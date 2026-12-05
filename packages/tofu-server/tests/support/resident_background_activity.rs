//! Public activity reads against the actual resident command-control handler.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistry, CommandControlClient, CommandControlServer, ResidentControlHandler,
    SwarmAgentState, SwarmSessionState,
};

const PATH: &str = "/api/v4/activity/background";

#[test]
fn split_activity_reads_only_the_current_owners_live_resident_snapshot() {
    let root = scratch("resident-background-activity");
    let authority = fake_authority();
    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    for (owner, swarm) in [(1, "owned-swarm"), (2, "foreign-swarm")] {
        handler.swarms.register(SwarmSessionState {
            owner_user_id: owner,
            swarm_id: swarm.into(),
            swarm_run_id: format!("{swarm}-run"),
            task_aliases: vec![],
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents: vec![SwarmAgentState {
                agent_id: format!("{swarm}-agent"),
                role: "writer".into(),
                status: "running".into(),
                cancel: CancelToken::new(),
            }],
        });
    }
    let control =
        CommandControlServer::start("background-activity-fixture", handler, None).unwrap();
    let endpoint = control.endpoint();
    let expected =
        CommandControlClient::call(endpoint, "background_activity", "", 1, json!({}), None)
            .unwrap();
    assert_eq!(expected["swarms"].as_array().unwrap().len(), 1);
    assert_eq!(expected["swarms"][0]["swarm_id"], "owned-swarm-run");
    assert_eq!(expected["swarms"][0]["swarm_key"], "owned-swarm");
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let state_path = data_dir.join("execution-service.json");
    std::fs::write(
        &state_path,
        json!({
            "format":"tofu.execution-service/v1","state":"ready","serviceId":endpoint.service_id,
            "commandControl":endpoint.to_json(),"pid":std::process::id(),"processStartTime":ticks,
        })
        .to_string(),
    )
    .unwrap();
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_PROJECT_PATH");
        },
    );
    let actual = json_response(&get(server.address, PATH), 200);
    assert_eq!(actual["data"], expected);
    std::fs::remove_file(state_path).unwrap();
    let unconfirmed = json_response(&get(server.address, PATH), 503);
    assert_eq!(unconfirmed["code"], "execution_host_unavailable");
}
