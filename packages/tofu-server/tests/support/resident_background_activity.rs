//! Public activity reads against the actual resident command-control handler,
//! and the front door's quiescence answer read from the same resident engine.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistration, ActiveTurnRegistry, CommandControlClient, CommandControlServer,
    ControlEndpoint, ResidentControlHandler, SwarmAgentState, SwarmSessionState,
};

const PATH: &str = "/api/v4/activity/background";

fn publish_service_record(
    root: &std::path::Path,
    endpoint: &ControlEndpoint,
) -> std::path::PathBuf {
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
    state_path
}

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
    let state_path = publish_service_record(&root, endpoint);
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

/// The front door must report the resident engine's own count, and must say
/// `unknown` — never the constant `quiet` — when that engine can no longer be
/// read. Before the fix this route answered `{"quiet":true,"in_flight":0}`
/// while the engine ran live attempts.
#[test]
fn quiescence_reports_the_resident_engines_attempts_or_an_honest_unknown() {
    let root = scratch("resident-quiescence");
    let authority = fake_authority();
    let registry = ActiveTurnRegistry::new();
    let handler = ResidentControlHandler::new(std::sync::Arc::clone(&registry));
    let control = CommandControlServer::start("quiescence-fixture", handler, None).unwrap();
    let endpoint = control.endpoint();
    let state_path = publish_service_record(&root.join("manager-runtime"), endpoint);
    let legacy_path = publish_service_record(&root, endpoint);
    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |_, command| {
            command
                .env("TOFU_PROCESS_ROLE", "api")
                .env_remove("TOFU_PROJECT_PATH")
                .env(
                    tofu_contracts::MANAGED_EXECUTION_STATE_FILE_ENV,
                    &state_path,
                );
        },
    );

    // Idle engine: a measured zero is the only honest `quiet`.
    let idle = json_response(&get(server.address, "/health/quiescence"), 200);
    assert_eq!(idle["state"], "measured", "{idle}");
    assert_eq!(idle["source"], "engine_control_health", "{idle}");
    assert_eq!(idle["in_flight"], 0, "{idle}");
    assert_eq!(idle["quiet"], true, "{idle}");

    // Two live attempts in the engine's registry.
    let mut guards = Vec::new();
    for task in ["conversation-attempt:att-q1", "conversation-attempt:att-q2"] {
        guards.push(
            registry
                .register(ActiveTurnRegistration {
                    owner_user_id: 1,
                    task_id: task.into(),
                    conversation_id: "conv-quiescence".into(),
                    turn_id: "turn-1".into(),
                    attempt_id: "att-q".into(),
                    status: "running".into(),
                    cancel: CancelToken::new(),
                    pid: None,
                })
                .unwrap(),
        );
    }
    let busy = json_response(&get(server.address, "/health/quiescence"), 200);
    assert_eq!(busy["state"], "measured", "{busy}");
    assert_eq!(busy["in_flight"], 2, "{busy}");
    assert_eq!(busy["quiet"], false, "{busy}");
    assert_eq!(busy["quiescent"], false, "{busy}");

    // The engine goes away: the front door loses its only measurement and says
    // so instead of claiming an idle engine.
    drop(guards);
    std::fs::remove_file(&state_path).unwrap();
    assert!(legacy_path.is_file());
    let gone = json_response(&get(server.address, "/health/quiescence"), 200);
    assert_eq!(gone["state"], "unknown", "{gone}");
    assert_eq!(gone["quiet"], serde_json::Value::Null, "{gone}");
    assert_eq!(gone["quiescent"], serde_json::Value::Null, "{gone}");
    assert_eq!(gone["in_flight"], serde_json::Value::Null, "{gone}");
    assert!(
        gone["reason"].as_str().unwrap_or_default().len() > 8,
        "an unknown answer must carry the reason it could not look: {gone}"
    );
}
