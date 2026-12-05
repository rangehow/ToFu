//! Authenticated HTTP adaptation of the resident swarm control protocol.

use super::*;
use crate::routes::{v4_forbidden, v4_json_response, v4_problem, v4_service_unavailable};

pub(super) async fn dispatch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    swarm: &str,
    agent: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some((ctx, _)) = principal.zip(require_owner_id(principal)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("agents:swarm") {
        return v4_forbidden(method, "Scope agents:swarm required", path, request_id);
    }
    let execution = routes
        .task_execution()
        .cloned()
        .expect("mounted swarm control");
    let principal = ctx.clone();
    let swarm = swarm.to_owned();
    let agent = agent.map(str::to_owned);
    match tokio::task::spawn_blocking(move || {
        execution.control_swarm(&principal, &swarm, agent.as_deref())
    })
    .await
    {
        Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Ok(Err(error)) => v4_problem(
            method,
            error.status,
            &error.code,
            &error.title,
            &error.detail,
            path,
            request_id,
        ),
        Err(_) => v4_service_unavailable(
            method,
            "The resident execution owner did not confirm the swarm control.",
            path,
            request_id,
        ),
    }
}
