//! Read-only census of indexed requests refused by the production execution gate.

use http::{Method, StatusCode};
use serde_json::Value;
use std::path::PathBuf;
use tofu_server::{compose, config::ServerConfig, logging::LogLevel};

#[test]
fn audit_indexed_resident_execution_routes() {
    use tofu_front_host::RequestGate;
    use tofu_server::execution::{is_execution_request, ExecutionGate};

    let index: Value = serde_json::from_str(include_str!(
        "../../../contracts/api_endpoint_index_v1.json"
    ))
    .expect("valid endpoint index");
    let composition = compose(ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: PathBuf::from("static"),
        index_file: PathBuf::from("index.html"),
        data_dir: PathBuf::from("data"),
        storage: None,
        proxy_secret: None,
        log_level: LogLevel::Info,
    })
    .expect("standalone production composition");
    let gate = ExecutionGate::new(composition.execution);
    let mut admitted = Vec::new();
    let mut refused = Vec::new();
    for endpoint in index["endpoints"].as_array().expect("indexed endpoints") {
        let method: Method = endpoint["method"].as_str().unwrap().parse().unwrap();
        let template = endpoint["path"].as_str().unwrap();
        let path = template
            .split('/')
            .map(|segment| {
                if segment.starts_with('<') && segment.ends_with('>') {
                    "audit-id"
                } else {
                    segment
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        if !is_execution_request(&method, &path) {
            continue;
        }
        let endpoint = format!("{method} {template}");
        match gate.refuse(&method, &path) {
            None => admitted.push(endpoint),
            Some(refusal) => {
                assert_eq!(refusal.status, StatusCode::NOT_IMPLEMENTED, "{endpoint}");
                assert_eq!(
                    refusal.code, "execution_operation_unsupported",
                    "{endpoint}"
                );
                refused.push(endpoint);
            }
        }
    }
    eprintln!("Resident execution gate admitted ({}):", admitted.len());
    for endpoint in &admitted {
        eprintln!("  {endpoint}");
    }
    eprintln!("Resident execution gate returned 501 ({}):", refused.len());
    for endpoint in refused {
        eprintln!("  {endpoint}");
    }
    for endpoint in [
        "POST /api/v4/tasks/start",
        "POST /api/v4/tasks/<task_id>/tool_result",
        "POST /api/v4/tasks/<task_id>/abort",
        "POST /api/v4/chat/abort/<task_id>",
        "POST /api/v4/chat/human-response",
        "POST /api/v4/chat/stdin-response",
        "POST /api/v4/chat/interrupt-command/<task_id>",
        "POST /api/v4/chat/background-command/<task_id>",
        "POST /api/v4/agents/swarm/abort/<task_id>",
        "POST /api/v4/swarm/abort/<task_id>",
        "POST /api/v4/swarm/runs/<swarm_id>/agents/<agent_id>/stop",
    ] {
        assert!(admitted.iter().any(|item| item == endpoint), "{endpoint}");
    }
}
