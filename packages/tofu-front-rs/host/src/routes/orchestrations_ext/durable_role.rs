//! Admission and cancellation for the resident's owner-scoped text role jobs.

use super::*;
use tofu_orchestration::engine_runtime::TextRoleFlow;
use tofu_orchestration::graph::project_definition_layout;
use tofu_orchestration::recovery_runtime::build_begin_events;

const RUN_PREFIX: &str = "orch_role_";
pub(super) const WORKER_PREFIX: &str = "orchestration-role:";

pub(crate) fn is_run_id(value: &str) -> bool {
    value.strip_prefix(RUN_PREFIX).is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    owner: i64,
    tenant: &str,
    source: &str,
    orch_id: &str,
    input: &str,
    created_by: &str,
    plan: TextRoleFlow,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !tenant.is_empty() {
        return None;
    }
    let execution = routes.task_execution()?.clone();
    if !tokio::task::spawn_blocking(move || execution.supports_durable_orchestration_role(owner))
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let Ok(random) = random_hex(16) else {
        return Some(v4_internal_error(
            method,
            "RunServiceError",
            path,
            request_id,
        ));
    };
    let run_id = format!("{RUN_PREFIX}{random}");
    let messages = plan.messages();
    let definition = project_definition_layout(&plan.definition);
    let journal = build_begin_events(&definition, input, &Map::new(), "", false, None);
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("tenant_id".into(), json!(tenant)),
        ("run_id".into(), json!(run_id)),
        ("orch_id".into(), json!(orch_id)),
        ("name".into(), definition["name"].clone()),
        ("input".into(), json!(input)),
        ("created_by".into(), json!(created_by)),
        (
            "native_text_role".into(),
            json!({
                "version":1, "definition":definition, "node_id":plan.node["id"],
                "model":plan.model_route["resolved_model"], "messages":messages, "events":journal,
            }),
        ),
    ]);
    Some(
        match routes
            .command(
                "orchestration.run.create",
                payload,
                Some(format!("orchestration-role-admit:{run_id}")),
            )
            .await
        {
            Ok(receipt) if receipt["native_text_role"] == true && receipt["runId"] == run_id => {
                super::control_start::start_response(
                    method,
                    &run_id,
                    source,
                    &plan.inspection,
                    true,
                    request_id,
                )
            }
            Ok(_) => v4_internal_error(method, "RunServiceError", path, request_id),
            Err(error) => {
                crate::routes::v4_storage_problem(method, &error, path, request_id, false)
            }
        },
    )
}

pub(crate) async fn request_cancel(
    routes: &NativeRoutes,
    owner: i64,
    run_id: &str,
) -> Result<Value, crate::routes::RouteStorageError> {
    let now = now_millis();
    routes
        .command(
            "worker_job.request_cancel",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("task_id".into(), json!(format!("{WORKER_PREFIX}{run_id}"))),
                ("reason".into(), json!("orchestration_stopped")),
                ("now_ms".into(), json!(now)),
            ]),
            Some(format!("orchestration-role-stop:{run_id}:{now}")),
        )
        .await
}
