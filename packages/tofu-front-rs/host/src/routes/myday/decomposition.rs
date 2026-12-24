//! Detached owner-scoped model flights for My Day goal decomposition.

use super::{cas_update_goal, evidence, get_goal_row, goal_is_linked, GoalError};
use crate::auth::AuthContext;
use crate::routes::devices::DesktopCommands;
use crate::routes::execution::{HeadlessTextRequest, HeadlessTextTarget, SharedTaskExecutionPort};
use crate::routes::http_client::{resolve_secret_plaintext, ResolvedProviderTarget};
use crate::routes::{
    now_millis, now_seconds, require_owner_id, tenant_id_str, v4_json_response,
    v4_problem_with_code, v4_unauthorized, NativeRoutes, RouteStore,
};
use crate::BoxBody;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tofu_business_domains::myday::{dispatch, MyDayState};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_bounded;
use tofu_knowledge_studio::daily_report::llm::extract_json;
use tokio::sync::watch;

mod codex;

// The text dispatch contract's default maximum output allowance.
const DISPATCH_CHAT_MAX_OUTPUT_TOKENS: u64 = 4096;

type Key = (i64, String, String);
type Completion = Result<Value, Failure>;
type Receiver = watch::Receiver<Option<Completion>>;

#[derive(Clone, Default)]
pub(in crate::routes) struct Flights(Arc<Mutex<HashMap<Key, Receiver>>>);

impl Flights {
    pub(super) fn active_goals(
        &self,
        owner: i64,
        tenant: &str,
    ) -> std::collections::HashSet<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
    routes: &NativeRoutes,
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
        let mut flights = routes
            .myday_decompositions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        flights
            .entry(key.clone())
            .or_insert_with(|| {
                let (send, receive) = watch::channel(None);
                let active = routes.myday_decompositions.clone();
                let store = routes.route_store().clone();
                let config = routes.config_dir();
                let execution = routes.task_execution().cloned();
                let desktop = routes.desktop_commands.clone();
                let route_health = Arc::clone(&routes.route_health);
                crate::spawn_task(async move {
                    // Join separately so a worker panic also releases this flight.
                    let worker_key = key.clone();
                    let outcome = crate::spawn_task(async move {
                        run(
                            &store,
                            &config,
                            &worker_key,
                            execution,
                            desktop,
                            route_health,
                        )
                        .await
                    })
                    .await
                    .unwrap_or(Err(Failure::Model(StatusCode::INTERNAL_SERVER_ERROR)));
                    let mut flights = active.0.lock().unwrap_or_else(|e| e.into_inner());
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

async fn run(
    store: &RouteStore,
    config: &std::path::Path,
    (owner, tenant, goal_id): &Key,
    execution: Option<SharedTaskExecutionPort>,
    desktop: Arc<DesktopCommands>,
    route_health: crate::routes::SharedOwnerRouteHealth,
) -> Completion {
    let (goal, _) = get_goal_row(store, *owner, goal_id).await?;
    let workers = if let Some(link) = goal.get("link").filter(|link| !link.is_null()) {
        let busy = evidence::busy(store, *owner)
            .await
            .map_err(GoalError::Storage)?;
        let (workers, _) = evidence::linked_workers(store, *owner, link, &busy)
            .await
            .map_err(GoalError::Storage)?;
        workers
    } else {
        Vec::new()
    };
    let messages = call(
        "myday_decompose_build_messages",
        &json!({"goal": goal, "workers": workers}),
    )?;
    let messages = messages
        .as_array()
        .ok_or(Failure::Model(StatusCode::INTERNAL_SERVER_ERROR))?;
    let selection = authorized_text_target_with_health(
        store,
        config,
        *owner,
        tenant,
        execution.is_some(),
        &route_health,
    )
    .await?;
    let content = match selection {
        TextTarget::Regular(target, endpoint, outputs) => {
            execute_regular_text(
                execution.as_ref(),
                *owner,
                tenant,
                &target,
                &endpoint,
                messages,
                outputs,
                "myday_decompose",
            )
            .await
        }
        TextTarget::Codex(route) => {
            route
                .complete(store, config, execution.as_ref(), messages, Some(desktop))
                .await
        }
    }
    .map_err(Failure::Model)?;
    let parsed = extract_json(&content, true).ok_or(Failure::Model(StatusCode::BAD_GATEWAY))?;
    let proposals = call("myday_decompose_parse_items", &json!({"data": parsed}))?;
    if !proposals.is_array() {
        return Err(Failure::Model(StatusCode::BAD_GATEWAY));
    }
    let updated = cas_update_goal(store, *owner, goal_id, true, |current| {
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
    let busy = if goal_is_linked(&updated) {
        evidence::busy(store, *owner).await.ok()
    } else {
        None
    };
    Ok(evidence::project_goal(store, *owner, &updated, busy.as_deref(), false).await)
}

fn call(operation: &str, payload: &Value) -> Result<Value, Failure> {
    dispatch(&mut MyDayState, operation, payload)
        .map_err(|_| Failure::Model(StatusCode::INTERNAL_SERVER_ERROR))
}

enum TextTarget {
    Regular(ResolvedProviderTarget, String, u64),
    Codex(codex::Route),
}

async fn authorized_text_target_with_health(
    store: &RouteStore,
    config: &std::path::Path,
    owner: i64,
    tenant: &str,
    resolver_present: bool,
    route_health: &crate::routes::SharedOwnerRouteHealth,
) -> Result<TextTarget, Failure> {
    use tofu_model_routing::capability_rank::load_cached_aa_snapshot;
    use tofu_model_routing::domain::{NativeModelSelection, ProviderOfferingRef};
    use tofu_model_routing::native_route::{
        capability_routes_for_authority_with_intelligence, native_route_finalize,
        native_route_prepare,
    };
    use tofu_model_routing::selection::CompiledAuthority;
    use tofu_model_routing::traversal::{compile_candidates, CompileOptions};

    let unavailable = Failure::Model(StatusCode::SERVICE_UNAVAILABLE);
    let mut query = Map::new();
    query.insert("owner_user_id".to_owned(), Value::from(owner));
    query.insert("tenant_id".to_owned(), Value::String(tenant.to_owned()));
    let mut row = store
        .query("model_routing.get", query.clone())
        .await
        .map_err(|error| Failure::Goal(GoalError::Storage(error)))?;
    let revision = row["revision"]
        .as_i64()
        .ok_or_else(|| unavailable.clone())?;
    let authority = CompiledAuthority::from_normalized(row["document"].take())
        .map_err(|_| unavailable.clone())?;
    let now = now_seconds();
    let options = CompileOptions {
        required_capabilities: vec!["text".into()],
        required_protocols: ["openai", "anthropic", "local", "openai_responses"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        required_context: 1,
        price_currency: "USD".into(),
        now,
        health_now: Some(now),
        ..CompileOptions::default()
    };
    let aa_snapshot = load_cached_aa_snapshot(config, options.now);
    let supported = capability_routes_for_authority_with_intelligence(
        &authority,
        "text",
        &options.required_protocols,
        options.now,
        aa_snapshot.as_deref(),
    )
    .map_err(|_| unavailable.clone())?;
    let mut stopped = false;
    let snapshot = read_key_health(config).await?;
    let mut health = if supported.is_empty() {
        crate::routes::new_route_health_table()
    } else {
        crate::routes::route_health_for_owner_from_store(store, route_health, owner, tenant).await
    };
    for choice in supported {
        let Some(provider_id) = choice["provider_id"].as_str() else {
            continue;
        };
        let Some(offering_id) = choice["offering_id"].as_str() else {
            continue;
        };
        let selection = NativeModelSelection {
            model: None,
            provider_offering: Some(ProviderOfferingRef {
                provider_id: provider_id.into(),
                offering_id: offering_id.into(),
            }),
            preferred_provider_id: provider_id.into(),
        };
        let compiled = compile_candidates(&authority, &selection, &options, Some(&mut health))
            .map_err(|_| unavailable.clone())?;
        for candidate in compiled.candidates {
            let candidate = candidate.to_json();
            let Some(credential) = candidate["credential"]["credential_id"].as_str() else {
                continue;
            };
            let key = format!("owner:{owner}:{provider_id}::{credential}");
            if !key_is_enabled(
                &snapshot,
                &key,
                candidate["deployment"]["wire_model_id"]
                    .as_str()
                    .unwrap_or_default(),
            )? {
                stopped = true;
                continue;
            }
            let Ok(prepared) = native_route_prepare(
                std::slice::from_ref(&candidate),
                owner,
                tenant,
                revision,
                resolver_present,
                None,
            ) else {
                continue;
            };
            let reference = prepared["secret_reference"].as_str().unwrap_or_default();
            let secret = if reference.is_empty() {
                None
            } else {
                let Some(secret) =
                    resolve_secret_plaintext(store, config, owner, tenant, reference).await
                else {
                    continue;
                };
                Some(secret)
            };
            let Ok(binding) = native_route_finalize(
                &candidate,
                prepared["base_url"].as_str().unwrap_or_default(),
                prepared["headers"]
                    .as_object()
                    .ok_or_else(|| unavailable.clone())?,
                prepared["metadata"]
                    .as_object()
                    .ok_or_else(|| unavailable.clone())?,
                secret.as_deref(),
                owner,
                tenant,
                revision,
                &[],
                false,
                None,
            ) else {
                continue;
            };
            let info = &binding["metadata"];
            let private = &binding["private"];
            let Some(endpoint) = private["endpoint"].as_str() else {
                continue;
            };
            if private["oauth"] == "codex" {
                if let Some(route) = codex::Route::issue(
                    &authority.document,
                    &candidate,
                    &binding,
                    Value::Object(query.clone()),
                    revision,
                    config,
                )
                .await
                {
                    return Ok(TextTarget::Codex(route));
                }
                if private["codex_account_fingerprints"].is_null() {
                    continue;
                }
                return Err(unavailable);
            }
            if !endpoint.starts_with("https://") && info["local_inference"] != true {
                continue;
            }
            let target = ResolvedProviderTarget {
                model_id: info["logical_model"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                wire_model: info["wire_model"].as_str().unwrap_or_default().to_owned(),
                provider_id: info["provider_id"].as_str().unwrap_or_default().to_owned(),
                base_url: info["base_url"].as_str().unwrap_or_default().to_owned(),
                protocol: info["protocol"].as_str().unwrap_or_default().to_owned(),
                api_key: String::new(),
                extra_headers: private["headers"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                    .collect(),
                paid_chat: None,
            };
            let outputs = info["max_output_tokens"]
                .as_u64()
                .filter(|&limit| limit > 0)
                .map_or(DISPATCH_CHAT_MAX_OUTPUT_TOKENS, |limit| {
                    limit.min(DISPATCH_CHAT_MAX_OUTPUT_TOKENS)
                });
            return Ok(TextTarget::Regular(target, endpoint.to_owned(), outputs));
        }
    }
    Err(if stopped {
        Failure::Model(StatusCode::PAYMENT_REQUIRED)
    } else {
        unavailable
    })
}

async fn read_key_health(config: &std::path::Path) -> Result<Value, Failure> {
    let unavailable = || Failure::Model(StatusCode::SERVICE_UNAVAILABLE);
    let path = config.join("key_stats.json");
    let bytes = match crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES)
    })
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Ok(Err(_)) | Err(_) => return Err(unavailable()),
    };
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}

fn key_is_enabled(snapshot: &Value, key: &str, model: &str) -> Result<bool, Failure> {
    let empty = serde_json::Map::new();
    let stats = snapshot
        .get("stats")
        .or_else(|| snapshot.get("keys"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let overrides = snapshot
        .get("overrides")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let (enabled, _) =
        tofu_core_utils::key_stats::eval_is_key_enabled(key, model, true, &[], stats, overrides);
    Ok(enabled)
}

/// Authorized owner text target (standard provider or Codex OAuth fallback)
/// shared with sibling routes such as `POST /api/v4/orchestrations/compose`.
pub(crate) struct AuthorizedTextTarget {
    owner: i64,
    tenant: String,
    target: TextTarget,
}

#[allow(clippy::too_many_arguments)]
async fn execute_regular_text(
    execution: Option<&SharedTaskExecutionPort>,
    owner: i64,
    tenant: &str,
    target: &ResolvedProviderTarget,
    endpoint: &str,
    messages: &[Value],
    outputs: u64,
    lineage: &str,
) -> Result<String, StatusCode> {
    let Some(port) = execution else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let protocol = if endpoint == "responses" {
        "responses".to_owned()
    } else {
        target.protocol.clone()
    };
    let req = HeadlessTextRequest {
        tenant_id: tenant.to_owned(),
        lineage: lineage.to_owned(),
        target: HeadlessTextTarget {
            model_id: target.model_id.clone(),
            wire_model: target.wire_model.clone(),
            provider_id: target.provider_id.clone(),
            base_url: target.base_url.clone(),
            protocol,
            api_key: target.api_key.clone(),
            extra_headers: target.extra_headers.clone(),
        },
        system_prompt: None,
        messages: messages.to_vec(),
        temperature: Some(0.0),
        max_output_tokens: Some(outputs.max(1)),
        cancel: None,
    };
    match port.execute_headless_text(owner, req).await {
        Ok(Some(resp)) => Ok(resp.text),
        Ok(None) => Err(StatusCode::SERVICE_UNAVAILABLE),
        Err(err) => Err(err.status),
    }
}

impl AuthorizedTextTarget {
    pub(crate) async fn complete(
        self,
        routes: &NativeRoutes,
        messages: &[Value],
    ) -> Result<String, StatusCode> {
        match self.target {
            TextTarget::Regular(target, endpoint, outputs) => {
                execute_regular_text(
                    routes.task_execution(),
                    self.owner,
                    &self.tenant,
                    &target,
                    &endpoint,
                    messages,
                    outputs,
                    "orchestration_compose",
                )
                .await
            }
            TextTarget::Codex(route) => {
                let config = routes.config_dir();
                route
                    .complete(
                        routes.route_store(),
                        &config,
                        routes.task_execution(),
                        messages,
                        Some(routes.desktop_commands.clone()),
                    )
                    .await
            }
        }
    }
}

/// Resolve the owner's configured text model target (including Codex OAuth
/// fallback) through the shared model-routing and key-health checks.
pub(crate) async fn resolve_authorized_text_target(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
) -> Result<AuthorizedTextTarget, StatusCode> {
    let config = routes.config_dir();
    let target = authorized_text_target_with_health(
        routes.route_store(),
        &config,
        owner,
        tenant,
        routes.task_execution().is_some(),
        &routes.route_health,
    )
    .await
    .map_err(|failure| match failure {
        Failure::Model(status) => status,
        Failure::Goal(GoalError::Storage(error)) => error.http_status(),
        Failure::Goal(_) | Failure::Stale => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    Ok(AuthorizedTextTarget {
        owner,
        tenant: tenant.to_owned(),
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn decomposition_key_stats_rejects_symlink_fifo_and_oversized() {
        let missing_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_key_health(missing_dir.path()).await.ok(),
            Some(Value::Null)
        );

        let ok_dir = tempfile::tempdir().unwrap();
        let ok_file = ok_dir.path().join("key_stats.json");
        std::fs::write(&ok_file, r#"{"stats":{}}"#).unwrap();
        assert_eq!(
            read_key_health(ok_dir.path()).await.ok(),
            Some(json!({ "stats": {} }))
        );

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(&ok_file, sym_dir.path().join("key_stats.json")).unwrap();
            assert!(matches!(
                read_key_health(sym_dir.path()).await,
                Err(Failure::Model(StatusCode::SERVICE_UNAVAILABLE))
            ));

            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo = fifo_dir.path().join("key_stats.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                read_key_health(fifo_dir.path()),
            )
            .await
            {
                Ok(res) => assert!(matches!(
                    res,
                    Err(Failure::Model(StatusCode::SERVICE_UNAVAILABLE))
                )),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo);
                    panic!("read_key_health blocked on FIFO");
                }
            }
        }

        let big_dir = tempfile::tempdir().unwrap();
        let mut buf = br#"{"stats":{}}"#.to_vec();
        buf.resize(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1,
            b' ',
        );
        std::fs::write(big_dir.path().join("key_stats.json"), buf).unwrap();
        assert!(matches!(
            read_key_health(big_dir.path()).await,
            Err(Failure::Model(StatusCode::SERVICE_UNAVAILABLE))
        ));
    }
}
