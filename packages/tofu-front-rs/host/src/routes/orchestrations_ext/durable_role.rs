//! Admission and cancellation for the resident's owner-scoped text role jobs.

use super::*;
use crate::routes::execution::{DurableJobAvailability, DurableOrchestrationRole};
use tofu_orchestration::engine_runtime::{TextRoleChain, TextRoleFlow};
use tofu_orchestration::graph::project_definition_layout;
use tofu_orchestration::recovery_runtime::build_begin_events;

const RUN_PREFIX: &str = "orch_role_";
const CHAIN_RUN_PREFIX: &str = "orch_chain_";
pub(super) const WORKER_PREFIX: &str = "orchestration-role:";

pub(crate) fn is_run_id(value: &str) -> bool {
    valid_run_id(value, RUN_PREFIX) || valid_run_id(value, CHAIN_RUN_PREFIX)
}

fn valid_run_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(super) enum RolePlan {
    Single(TextRoleFlow),
    Chain(TextRoleChain),
    Checklist(TextRoleChain),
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
    plan: RolePlan,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !tenant.is_empty() {
        return None;
    }
    let execution = routes.task_execution()?.clone();
    use DurableOrchestrationRole::*;
    let (role, version) = match &plan {
        RolePlan::Checklist(chain) if chain.has_branches() => (FirstEdgeChecklist, 5),
        RolePlan::Checklist(_) => (Checklist, 4),
        RolePlan::Single(_) => (Single, 1),
        RolePlan::Chain(chain) if chain.has_branches() => (FirstEdgeBranch, 3),
        RolePlan::Chain(_) => (LinearChain, 2),
    };
    let availability =
        crate::spawn_blocking(move || execution.orchestration_worker_availability(owner, role))
            .await
            .unwrap_or(DurableJobAvailability::ProbeUnavailable);
    match availability {
        DurableJobAvailability::Available => {}
        DurableJobAvailability::Unsupported => return None,
        DurableJobAvailability::ProbeUnavailable => {
            return Some(crate::routes::v4_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "Could not verify the resident orchestration worker.",
                path,
                request_id,
            ));
        }
    }
    let Ok(random) = random_hex(16) else {
        return Some(v4_internal_error(
            method,
            "RunServiceError",
            path,
            request_id,
        ));
    };
    let run_id = format!(
        "{}{random}",
        if version > 1 {
            CHAIN_RUN_PREFIX
        } else {
            RUN_PREFIX
        }
    );
    let (definition, inspection, node_id, model, messages) = match &plan {
        RolePlan::Single(role) => (
            &role.definition,
            &role.inspection,
            &role.node["id"],
            &role.model_route["resolved_model"],
            role.messages(),
        ),
        RolePlan::Chain(chain) | RolePlan::Checklist(chain) => {
            let first = chain.next_step(&[])?;
            (
                &chain.definition,
                &chain.inspection,
                &first.node["id"],
                &first.model_route["resolved_model"],
                first.messages(),
            )
        }
    };
    let definition = project_definition_layout(definition);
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
                "version":version, "definition":definition, "node_id":node_id,
                "model":model, "messages":messages, "events":journal,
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
                    method, &run_id, source, inspection, true, request_id,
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
    if valid_run_id(run_id, CHAIN_RUN_PREFIX) {
        return routes
            .command(
                "orchestration.run.update_status",
                Map::from_iter([
                    ("user_id".into(), json!(owner)),
                    ("run_id".into(), json!(run_id)),
                    ("status".into(), json!("running")),
                    ("native_text_role_stop".into(), json!(true)),
                ]),
                Some(format!("orchestration-role-stop:{run_id}:{now}")),
            )
            .await;
    }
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
