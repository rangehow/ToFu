//! Read-only census of indexed requests refused by the production execution gate.

use http::{Method, StatusCode};
use serde_json::Value;
use std::sync::Arc;
use tofu_execution_host::{
    CancelToken, EventSink, HostError, NativeExecutionHost, SessionLauncher, SessionReport,
    StartRequest, TaskControl,
};
use tofu_server::native_execution::NativeExecution;

struct RejectingLauncher;

impl SessionLauncher for RejectingLauncher {
    fn launch(
        &self,
        _task: &StartRequest,
        _control: Arc<TaskControl>,
        _cancel: CancelToken,
        _sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        Err(HostError::LaunchFailed {
            detail: "test launcher".to_owned(),
        })
    }
}

fn execution() -> NativeExecution {
    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    NativeExecution::new(host)
}

#[test]
fn audit_indexed_resident_execution_routes() {
    use tofu_front_host::RequestGate;
    use tofu_server::execution::{is_execution_request, ExecutionGate};

    let index: Value = serde_json::from_str(include_str!(
        "../../../contracts/api_endpoint_index_v1.json"
    ))
    .expect("valid endpoint index");
    let gate = ExecutionGate::new(Arc::new(execution()));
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
        "POST /api/v4/tasks/<task_id>/abort",
        "POST /api/v4/chat/abort/<task_id>",
    ] {
        assert!(admitted.iter().any(|item| item == endpoint), "{endpoint}");
    }
}
