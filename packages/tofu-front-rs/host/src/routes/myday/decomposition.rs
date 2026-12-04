//! Detached owner-scoped model flights for My Day goal decomposition.

use super::{
    cas_update_goal, get_goal_row, load_newest_dispatch_rows, project_unlinked_goal_view, GoalError,
};
use crate::auth::AuthContext;
use crate::routes::http_client::{resolve_owner_provider_target, ResolvedProviderTarget};
use crate::routes::llm_live::auxiliary_chat_text;
use crate::routes::{
    now_millis, require_owner_id, tenant_id_str, v4_json_response, v4_problem_with_code,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tofu_business_domains::myday::{dispatch, MyDayState};
use tofu_knowledge_studio::daily_report::llm::extract_json;
use tokio::sync::watch;

// The text dispatch contract's default maximum output allowance.
const DISPATCH_CHAT_MAX_OUTPUT_TOKENS: u64 = 4096;

type Key = (i64, String, String);
type Completion = Result<Value, Failure>;
type Receiver = watch::Receiver<Option<Completion>>;

#[derive(Default)]
pub(in crate::routes) struct Flights(Mutex<HashMap<Key, Receiver>>);

impl Flights {
    pub(super) fn active_goals(
        &self,
        owner: i64,
        tenant: &str,
    ) -> std::collections::HashSet<String> {
        self.0
            .lock()
            .unwrap()
            .keys()
            .filter(|(goal_owner, goal_tenant, _)| *goal_owner == owner && goal_tenant == tenant)
            .map(|(_, _, goal)| goal.clone())
            .collect()
    }
}

#[derive(Clone)]
enum Failure {
    Goal(GoalError),
    Model(StatusCode),
    Stale,
}

impl From<GoalError> for Failure {
    fn from(error: GoalError) -> Self {
        Self::Goal(error)
    }
}

pub(super) async fn handle(
    routes: &Arc<NativeRoutes>,
    goal_id: String,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let key = (owner, tenant_id_str(principal), goal_id);
    let mut result = {
        let mut flights = routes.myday_decompositions.0.lock().unwrap();
        flights
            .entry(key.clone())
            .or_insert_with(|| {
                let (send, receive) = watch::channel(None);
                let routes = Arc::clone(routes);
                tokio::spawn(async move {
                    // Join separately so a worker panic also releases this flight.
                    let worker_routes = Arc::clone(&routes);
                    let worker_key = key.clone();
                    let outcome =
                        tokio::spawn(async move { run(&worker_routes, &worker_key).await })
                            .await
                            .unwrap_or(Err(Failure::Model(StatusCode::INTERNAL_SERVER_ERROR)));
                    let mut flights = routes.myday_decompositions.0.lock().unwrap();
                    send.send_replace(Some(outcome));
                    flights.remove(&key);
                });
                receive
            })
            .clone()
    };
    let outcome = result
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|value| value.clone())
        .unwrap_or(Err(Failure::Model(StatusCode::INTERNAL_SERVER_ERROR)));
    match outcome {
        Ok(goal) => v4_json_response(method, StatusCode::OK, &json!({"goal": goal}), request_id),
        Err(Failure::Goal(error)) => error
            .into_opt_response(method, path, request_id)
            .expect("goal failures have an HTTP projection"),
        Err(Failure::Model(status)) => v4_problem_with_code(
            method,
            status,
            "myday_decomposition_failed",
            "The configured model could not return goal suggestions",
            path,
            request_id,
        ),
        Err(Failure::Stale) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "myday_goal_changed",
            "The goal changed while suggestions were being generated",
            path,
            request_id,
        ),
    }
}

async fn run(routes: &NativeRoutes, (owner, tenant, goal_id): &Key) -> Completion {
    let (goal, _) = get_goal_row(routes, *owner, goal_id).await?;
    let mut workers = Value::Null;
    if let (Some(project), Some(source)) = (
        goal["link"]["projectPath"].as_str(),
        goal["link"]["sourceAttemptId"].as_str(),
    ) {
        if let Ok(rows) = load_newest_dispatch_rows(routes, *owner, project).await {
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|row| row["request"]["delegation"]["attemptId"] == source)
                .collect();
            workers = call("myday_evidence_worker_evidence", &json!({"rows": rows}))?;
        }
    }
    let messages = call(
        "myday_decompose_build_messages",
        &json!({"goal": goal, "workers": workers}),
    )?;
    let target = resolve_owner_provider_target(routes, *owner, tenant, None, None, "chat")
        .await
        .map_err(|_| Failure::Model(StatusCode::SERVICE_UNAVAILABLE))?;
    check_key_health(routes, *owner, &target).await?;
    let content = auxiliary_chat_text(
        &target,
        messages
            .as_array()
            .ok_or(Failure::Model(StatusCode::INTERNAL_SERVER_ERROR))?,
        DISPATCH_CHAT_MAX_OUTPUT_TOKENS,
    )
    .await
    .map_err(Failure::Model)?;
    let parsed = extract_json(&content, true).ok_or(Failure::Model(StatusCode::BAD_GATEWAY))?;
    let proposals = call("myday_decompose_parse_items", &json!({"data": parsed}))?;
    if !proposals.is_array() {
        return Err(Failure::Model(StatusCode::BAD_GATEWAY));
    }
    let updated = cas_update_goal(routes, *owner, goal_id, true, |current| {
        if current.get("text") != goal.get("text") || current.get("link") != goal.get("link") {
            return Ok(false);
        }
        let merged = call(
            "myday_goal_mutate_record_decomposition",
            &json!({
                "goal": current, "texts": proposals, "now_ms": now_millis(),
            }),
        )
        .ok()
        .and_then(|record| record.as_object().cloned())
        .ok_or_else(|| GoalError::BadRequest("Suggestions do not fit this goal".into()))?;
        *current = merged;
        Ok(true)
    })
    .await?;
    if updated.get("text") != goal.get("text") || updated.get("link") != goal.get("link") {
        return Err(Failure::Stale);
    }
    Ok(project_unlinked_goal_view(&updated))
}

fn call(operation: &str, payload: &Value) -> Result<Value, Failure> {
    dispatch(&mut MyDayState, operation, payload)
        .map_err(|_| Failure::Model(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn check_key_health(
    routes: &NativeRoutes,
    owner: i64,
    target: &ResolvedProviderTarget,
) -> Result<(), Failure> {
    // Public providers without stored credentials have no key-health identity.
    let Some(credential) = target.credential_id.as_deref() else {
        return Ok(());
    };
    let unavailable = Failure::Model(StatusCode::SERVICE_UNAVAILABLE);
    if credential.is_empty() {
        return Err(unavailable);
    }
    let path = routes.config_dir().join("key_stats.json");
    let snapshot: Value = match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| unavailable.clone())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(unavailable),
    };
    let key = format!("owner:{owner}:{}::{credential}", target.provider_id);
    let verdict = tofu_core_utils::key_stats::dispatch(
        &mut tofu_core_utils::rpc::RpcState::new(),
        "ks_is_key_enabled",
        &json!({
            "pk": key, "model": target.wire_model, "strict": true,
            "stats": snapshot["keys"], "overrides": snapshot["overrides"],
        }),
    )
    .map_err(|_| unavailable)?;
    if verdict["enabled"] == true {
        Ok(())
    } else {
        Err(Failure::Model(StatusCode::PAYMENT_REQUIRED))
    }
}
