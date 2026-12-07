use super::*;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use tofu_front_host::routes::execution::{TaskExecutionFailure, TaskExecutionPort};

struct ConfiguredExecution;

impl TaskExecutionPort for ConfiguredExecution {
    fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
        panic!("scheduled delivery starts via the durable worker queue")
    }

    fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
        panic!("scheduled delivery does not abort another task")
    }
}

#[tokio::test]
async fn manual_scheduled_agent_dispatch_uses_the_native_storage_receipt() {
    let store = MockApiStore::new();
    store.seed_scheduled_task(
        1,
        "watcher",
        json!({"id":"watcher","user_id":1,"task_type":"agent",
            "target_conv_id":"target","tools_config":{"model":"ignore","search":true}}),
    );
    store.seed_conversation(
        1,
        "target",
        json!({"metadata":{"rev":42,"settings":{"model":"gpt-4.1","planMode":false}}}),
    );
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_task_execution(Arc::new(ConfiguredExecution));
    let owner = auth_ctx(1, &["admin"]);
    let foreign = auth_ctx(2, &["admin"]);
    let headers = HeaderMap::new();
    let trigger = |principal| {
        routes.handle(
            &Method::POST,
            "/api/v4/scheduler/tasks/watcher/trigger",
            None,
            &headers,
            Default::default(),
            Some(principal),
            "manual-delivery",
        )
    };
    assert_eq!(
        trigger(&foreign).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert!(store.recorded_commands().is_empty());
    store.push_override("scheduler.task.update", Ok(json!({"outcome":"busy"})));
    assert_eq!(
        trigger(&owner).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    store.push_override(
        "scheduler.task.update",
        Ok(json!({"outcome":"started","execution_task_id":"scheduled-job"})),
    );
    let response = trigger(&owner).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let decoded: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(decoded["data"]["execution_task_id"], "scheduled-job");
    let commands = store.recorded_commands();
    assert_eq!(commands.len(), 2);
    let delivery = &commands[1].payload["manual_delivery"];
    assert_eq!(delivery["target"], "target");
    assert_eq!(delivery["expected_revision"], 42);
    assert_eq!(delivery["config"]["model"], "gpt-4.1");
    assert_eq!(delivery["tools_config"]["model"], "ignore");
    assert_eq!(
        commands[1].command_id.as_deref(),
        delivery["command_id"].as_str()
    );
}
