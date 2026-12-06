//! Resolve a queued Worker original through its Coordinator and registered checkout.

use super::{capture, single_root, NativeRoutes, UNAVAILABLE, UNKNOWN_WORKER};
use crate::routes::router;
use serde_json::{json, Map, Value};
use std::path::Path;
use tofu_contracts::project_dispatch::{segmented_ready, DispatchDocument};
use tofu_project::dispatch_repo_ext::seg_key;

#[derive(PartialEq)]
struct Checkout {
    project: String,
    binding_revision: i64,
    assignment_document: String,
    assignment_version: u64,
    workspace: Value,
}

async fn registered_checkout(
    routes: &NativeRoutes,
    owner: i64,
    coordinator: &str,
    assignment: &str,
) -> Result<Checkout, &'static str> {
    let conversation = routes
        .query(
            "conversation.get",
            payload(json!({"user_id":owner,"conv_id":coordinator,"derive_messages":false})),
        )
        .await
        .map_err(|_| UNAVAILABLE)?;
    let raw_project = text(&conversation["metadata"]["settings"]["projectPath"])?;
    let binding = router::read_coordination_binding(routes, owner, raw_project)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let project = binding.project_path;
    if binding.revision <= 0
        || binding.availability != "available"
        || binding.conversation_id != coordinator
        || !Path::new(&project).is_absolute()
        || project == "/"
        || project == router::watchdog_location(routes, owner)
    {
        return Err(UNKNOWN_WORKER);
    }
    let read_document = |collection: &str, id: &str| {
        routes.query(
            "project.dispatch.get",
            payload(
                json!({"user_id":owner,"project_path":project,"collection":collection,"id":id}),
            ),
        )
    };
    let segment = seg_key(assignment);
    let (direct, segmented) = tokio::try_join!(
        read_document("assignments", assignment),
        read_document("assignments", &segment),
    )
    .map_err(|_| UNAVAILABLE)?;
    let document = DispatchDocument::resolve_envelopes(assignment, &segment, direct, segmented)
        .ok()
        .flatten()
        .ok_or(UNKNOWN_WORKER)?;
    if document.is_segmented() {
        let head = read_document("head", "root")
            .await
            .map_err(|_| UNAVAILABLE)?;
        if !segmented_ready(&head["value"]) {
            return Err(UNKNOWN_WORKER);
        }
    }
    let record = document.record();
    if record["request"]["projectPath"] != project
        || record["request"]["coordinatorId"] != coordinator
        || record["grant"]["owner"] != owner
        || record["grant"].get("tenant") != Some(&Value::Null)
    {
        return Err(UNKNOWN_WORKER);
    }
    let task = assigned_task(routes, owner, record).await?;
    let workspace = routes
        .query(
            "integration.workspace.get",
            payload(json!({"user_id":owner,"project_root":project,"task_id":task})),
        )
        .await
        .map_err(|_| UNAVAILABLE)?;
    if workspace["user_id"] != owner
        || workspace["project_root"] != project
        || workspace["task_id"] != task
        || text(&workspace["state"])? == "discarded"
    {
        return Err(UNKNOWN_WORKER);
    }
    Ok(Checkout {
        project,
        binding_revision: binding.revision,
        assignment_document: document.storage_id,
        assignment_version: document.version,
        workspace,
    })
}

async fn assigned_task(
    routes: &NativeRoutes,
    owner: i64,
    record: &Value,
) -> Result<String, &'static str> {
    let execution = &record["execution"];
    match execution.get("taskId") {
        Some(Value::String(task)) if !task.is_empty() => return Ok(task.clone()),
        Some(Value::String(_)) | Some(Value::Null) | None => {}
        Some(_) => return Err(UNKNOWN_WORKER),
    }

    // Older assignments kept the task ID on their accepted Attempt.
    let attempt_id = text(&execution["attemptId"])?;
    let turn_id = text(&execution["turnId"])?;
    let recipient = text(&record["request"]["recipientId"])?;
    let revision = record["grant"]["revision"]
        .as_u64()
        .filter(|revision| *revision > 0)
        .ok_or(UNKNOWN_WORKER)?;
    let attempt = routes
        .query(
            "turn.attempt.get",
            payload(
                json!({"user_id":owner,"attempt_id":attempt_id,"include_execution_config":true}),
            ),
        )
        .await
        .map_err(|_| UNAVAILABLE)?;
    let admission = &attempt["config"]["_projectDispatchAdmission"];
    if attempt["attemptId"] != attempt_id
        || attempt["turnId"] != turn_id
        || attempt["conversationId"] != recipient
        || admission["version"] != 1
        || admission["assignmentId"] != record["id"]
        || admission["owner"] != owner
        || admission.get("tenant") != Some(&Value::Null)
        || admission["projectPath"] != record["request"]["projectPath"]
        || admission["revision"] != revision
        || admission["recipientId"] != recipient
    {
        return Err(UNKNOWN_WORKER);
    }
    Ok(text(&attempt["taskId"])?.to_owned())
}

pub(in crate::routes::channels) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    origin: &Value,
    source: &Map<String, Value>,
    record: &Map<String, Value>,
) -> Result<(Vec<u8>, String), &'static str> {
    if origin["kind"] != "tool" || source.contains_key("project") || source.contains_key("artifact")
    {
        return Err(UNKNOWN_WORKER);
    }
    let coordinator = text(&origin["conversationId"])?;
    let assignment = text(source.get("worker").unwrap_or(&Value::Null))?;
    let root = single_root(source)?;
    let checkout = registered_checkout(routes, owner, coordinator, assignment).await?;
    if checkout.workspace["workspace_path"] != root
        || !Path::new(root).is_absolute()
        || root == "/"
        || root == checkout.project
    {
        return Err(UNKNOWN_WORKER);
    }
    let image = capture(Path::new(root), source, record).await?;
    if registered_checkout(routes, owner, coordinator, assignment).await? != checkout {
        return Err(UNKNOWN_WORKER);
    }
    image.verify(record)
}

fn text(value: &Value) -> Result<&str, &'static str> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or(UNKNOWN_WORKER)
}

fn payload(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(payload) => payload,
        _ => unreachable!("query payload is an object"),
    }
}
