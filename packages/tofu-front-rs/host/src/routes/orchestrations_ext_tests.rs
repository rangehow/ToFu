use super::*;
use crate::routes::{ApiStoragePort, RouteStorageError};
use http::header::CONTENT_TYPE;
use http_body_util::BodyExt;
use std::sync::Arc;

struct OrchTestStore {
    stored: HashMap<(i64, String, String), Value>,
}

impl ApiStoragePort for OrchTestStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "orchestration.definition.get" => {
                let owner = payload
                    .get("user_id")
                    .or_else(|| payload.get("owner_user_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let id = payload
                    .get("orchestration_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(self
                    .stored
                    .get(&(owner, tenant, id))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "model_routing.get" => Ok(Value::Null),
            other => panic!("unexpected query in orchestrations_ext test: {other}"),
        }
    }

    fn command(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("unexpected command in orchestrations_ext test: {operation}")
    }
}

fn test_principal(owner: i64, tenant: Option<&str>) -> AuthContext {
    AuthContext {
        key_id: "orch-test-key".to_owned(),
        name: "orch-test".to_owned(),
        scopes: ["chat".to_owned()].into_iter().collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: String::new(),
        tenant_id: tenant.map(str::to_owned),
    }
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

fn valid_flow_definition() -> Value {
    json!({
        "schema": tofu_orchestration::specs::SCHEMA_ID,
        "name": "Review Pipeline",
        "nodes": [
            {"id": "start", "type": "control", "kind": "start"},
            {"id": "worker1", "type": "role", "role": "worker", "params": {"objective": "Draft solution"}},
            {"id": "stop", "type": "control", "kind": "stop"}
        ],
        "edges": [
            {"from": "start", "to": "worker1"},
            {"from": "worker1", "to": "stop"}
        ]
    })
}

async fn read_body_json(response: Response<BoxBody>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn plan_inline_valid_definition_returns_steps_and_inspection() {
    let store = Arc::new(OrchTestStore {
        stored: HashMap::new(),
    });
    let routes = NativeRoutes::with_store(store);
    let principal = test_principal(7, Some("team"));
    let body = serde_json::to_vec(&json!({ "definition": valid_flow_definition() })).unwrap();

    let response = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/plan",
        &json_headers(),
        &body,
        Some(&principal),
        "req-plan-valid",
    )
    .await
    .expect("plan route matched");

    let (status, parsed) = read_body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{parsed}");
    let data = &parsed["data"];
    assert_eq!(data["ok"], json!(true));
    assert!(data["error"].is_null());
    assert_eq!(data["definitionSource"], json!("inline"));
    let steps = data["steps"].as_array().expect("plan steps array");
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["node_id"], json!("start"));
    assert_eq!(steps[0]["action"], json!("start"));
    assert_eq!(steps[1]["node_id"], json!("worker1"));
    assert_eq!(steps[1]["action"], json!("run-agent"));
    assert_eq!(steps[2]["node_id"], json!("stop"));
    assert_eq!(steps[2]["action"], json!("stop"));
    assert_eq!(
        data["inspection"]["format"],
        json!(tofu_orchestration::validation::INSPECTION_FORMAT)
    );
    assert_eq!(data["inspection"]["ok"], json!(true));
    assert!(data["warnings"].is_array());
    assert_eq!(data["contract"]["nodes"], json!(3));
    assert_eq!(data["contract"]["edges"], json!(2));
}

#[tokio::test]
async fn plan_inline_invalid_definition_returns_ok_false_and_error() {
    let store = Arc::new(OrchTestStore {
        stored: HashMap::new(),
    });
    let routes = NativeRoutes::with_store(store);
    let principal = test_principal(7, Some("team"));
    let invalid = json!({
        "nodes": [{"id": "start", "type": "control", "kind": "start"}],
        "edges": [{"from": "start", "to": "missing_node"}]
    });
    let body = serde_json::to_vec(&json!({ "definition": invalid })).unwrap();

    let response = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/plan",
        &json_headers(),
        &body,
        Some(&principal),
        "req-plan-invalid",
    )
    .await
    .expect("plan route matched");

    let (status, parsed) = read_body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{parsed}");
    let data = &parsed["data"];
    assert_eq!(data["ok"], json!(false));
    assert_eq!(data["steps"], json!([]));
    assert!(data["error"].as_str().is_some_and(|e| !e.is_empty()));
    assert_eq!(data["inspection"]["ok"], json!(false));
    assert_eq!(data["definitionSource"], json!("inline"));
}

#[tokio::test]
async fn plan_stored_definition_resolves_via_storage_and_404s_when_missing() {
    let mut stored = HashMap::new();
    stored.insert(
        (7, "team".to_owned(), "orch_saved".to_owned()),
        json!({
            "id": "orch_saved",
            "name": "Review Pipeline",
            "definition": valid_flow_definition(),
            "createdAt": 100,
            "updatedAt": 100,
        }),
    );
    let store = Arc::new(OrchTestStore { stored });
    let routes = NativeRoutes::with_store(store);
    let principal = test_principal(7, Some("team"));

    let body = serde_json::to_vec(&json!({ "id": "orch_saved" })).unwrap();
    let response = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/plan",
        &json_headers(),
        &body,
        Some(&principal),
        "req-plan-stored",
    )
    .await
    .expect("plan route matched");

    let (status, parsed) = read_body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{parsed}");
    let data = &parsed["data"];
    assert_eq!(data["ok"], json!(true));
    assert_eq!(data["definitionSource"], json!("stored:orch_saved"));
    assert_eq!(data["steps"].as_array().map(Vec::len), Some(3));
    assert_eq!(data["inspection"]["ok"], json!(true));

    let missing_body = serde_json::to_vec(&json!({ "id": "orch_missing" })).unwrap();
    let missing_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/plan",
        &json_headers(),
        &missing_body,
        Some(&principal),
        "req-plan-missing",
    )
    .await
    .expect("plan route matched");
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    let empty_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/plan",
        &json_headers(),
        b"{}",
        Some(&principal),
        "req-plan-empty",
    )
    .await
    .expect("plan route matched");
    assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn compose_validates_inputs_and_finalizes_model_output() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(OrchTestStore {
        stored: HashMap::new(),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(temp.path().to_path_buf());
    let principal = test_principal(7, Some("team"));

    for invalid_payload in [
        json!({}),
        json!({"requirement": "   "}),
        json!({"requirement": "build flow", "current": "not-an-object"}),
        json!({"requirement": "build flow", "history": "not-an-array"}),
    ] {
        let body = serde_json::to_vec(&invalid_payload).unwrap();
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/compose",
            &json_headers(),
            &body,
            Some(&principal),
            "req-compose-bad",
        )
        .await
        .expect("compose route matched");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{invalid_payload}");
    }

    // Without any configured text model, compose returns 503 Service Unavailable.
    let body = serde_json::to_vec(&json!({
        "requirement": "Create a researcher and writer pipeline",
        "history": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    let unavail = handle(
        &routes,
        &Method::POST,
        "/api/v4/orchestrations/compose",
        &json_headers(),
        &body,
        Some(&principal),
        "req-compose-503",
    )
    .await
    .expect("compose route matched");
    assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Verify JSON extraction, canonicalization, layout, and inspection shaping.
    let fenced = format!(
        "```json\n{}\n```",
        json!({
            "reply": "Built a simple worker pipeline.",
            "definition": valid_flow_definition(),
        })
    );
    let ok_result = finalize_compose_output(&fenced);
    assert_eq!(ok_result["ok"], json!(true));
    assert_eq!(ok_result["reply"], json!("Built a simple worker pipeline."));
    assert!(ok_result["error"].is_null());
    assert_eq!(ok_result["inspection"]["ok"], json!(true));
    assert_eq!(ok_result["validation"]["ok"], json!(true));
    assert!(tofu_orchestration::graph::has_definition_layout(
        &ok_result["definition"]
    ));

    let bad_def = finalize_compose_output(
        &json!({
            "reply": "Broken graph",
            "definition": {"nodes": [], "edges": [{"from": "a", "to": "b"}]}
        })
        .to_string(),
    );
    assert_eq!(bad_def["ok"], json!(false));
    assert!(bad_def["definition"].is_null());
    assert_eq!(bad_def["inspection"]["ok"], json!(false));
    assert!(bad_def["error"].as_str().is_some_and(|e| !e.is_empty()));

    let non_json = finalize_compose_output("not json at all");
    assert_eq!(non_json["ok"], json!(false));
    assert!(non_json["definition"].is_null());
    assert!(non_json["error"].as_str().is_some_and(|e| !e.is_empty()));
}
