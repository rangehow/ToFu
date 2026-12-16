//! Owner-visible attribution and live creator state for scheduled task reads.

use super::NativeRoutes;
use crate::routes::router::read_coordination_binding;
use serde_json::{json, Map, Value};
use tofu_project::dispatch_repo_ext::{seg_key, seg_validate_head};
use tofu_scheduler::authority::{attribution, evaluate_creator_state, read_grant};

const DISPATCH_STORAGE: &str = "tofu.project-dispatch-storage/v2";
const DISPATCH_CUTOVER: &str = "tofu.project-dispatch-cutover/v2";
const LEGACY_DISPATCH: &str = "project.dispatch.v1";

pub(super) async fn add_attribution(
    routes: &NativeRoutes,
    owner: i64,
    task: &mut Map<String, Value>,
) {
    let row = Value::Object(task.clone());
    let Ok(Some(grant)) = read_grant(&row) else {
        return;
    };
    let Ok(Some(Value::Object(fields))) = attribution(&row) else {
        return;
    };
    task.extend(fields);
    let state = creator_state(routes, owner, &grant)
        .await
        .unwrap_or_else(|reason| json!({"state":"unknown","reason":reason}));
    task.insert("creator_state".into(), state);
}

async fn creator_state(
    routes: &NativeRoutes,
    owner: i64,
    grant: &Value,
) -> Result<Value, &'static str> {
    let creator = &grant["creator"];
    let role = creator["role"].as_str().ok_or("invalid_creator")?;
    let project = grant["projectPath"].as_str().ok_or("invalid_creator")?;
    let conversation = creator["conversationId"].as_str();
    let record = if role == "worker" {
        let id = creator["assignmentId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("invalid_creator")?;
        read_assignment(routes, owner, project, id).await?
    } else {
        let binding = read_coordination_binding(routes, owner, project)
            .await
            .map_err(|_| "binding_unavailable")?;
        json!({"availability":binding.availability,"conversationId":binding.conversation_id})
    };
    Ok(evaluate_creator_state(role, &record, conversation))
}

async fn dispatch_get(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    collection: &str,
    id: &str,
) -> Result<Value, &'static str> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
    payload.insert(
        "collection".to_owned(),
        Value::String(collection.to_owned()),
    );
    payload.insert("id".to_owned(), Value::String(id.to_owned()));
    routes
        .query("project.dispatch.get", payload)
        .await
        .map_err(|_| "assignment_unavailable")
}

async fn read_assignment(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    id: &str,
) -> Result<Value, &'static str> {
    let head = dispatch_get(routes, owner, project, "head", "root").await?;
    if !head.is_null() {
        seg_validate_head(&head, owner, project, DISPATCH_STORAGE, DISPATCH_CUTOVER)
            .map_err(|_| "invalid_dispatch_head")?;
        if matches!(
            head["value"]["state"]["phase"].as_str(),
            Some("ready" | "copied")
        ) {
            let stored = dispatch_get(routes, owner, project, "assignments", &seg_key(id)).await?;
            let record = &stored["value"]["record"];
            return verify_assignment(record, project, id);
        }
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(LEGACY_DISPATCH.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{owner}:{}", seg_key(project))),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));
    let stored = routes
        .query("record.get", payload)
        .await
        .map_err(|_| "assignment_unavailable")?;
    let value = &stored["value"];
    let document = if value["format"] == DISPATCH_CUTOVER {
        &value["original"]
    } else {
        value
    };
    let mut matching = document["assignments"]
        .as_array()
        .ok_or("assignment_unavailable")?
        .iter()
        .filter(|row| row["id"] == id);
    let first = matching.next().ok_or("assignment_unavailable")?;
    if matching.next().is_some() {
        return Err("invalid_assignment");
    }
    verify_assignment(first, project, id)
}

fn verify_assignment(record: &Value, project: &str, id: &str) -> Result<Value, &'static str> {
    if record.is_null() {
        return Err("assignment_unavailable");
    }
    if record["id"] != id
        || record["request"]
            .get("projectPath")
            .is_some_and(|path| path != project)
        || !record["grant"].is_object()
    {
        return Err("invalid_assignment");
    }
    Ok(record.clone())
}
