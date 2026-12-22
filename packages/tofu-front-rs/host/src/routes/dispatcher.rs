//! O(1) first-segment prefix dispatcher and [`RouteRequest`] context for
//! [`NativeRoutes`].
//!
//! Replaces the 91-way linear `if let Some(...)` scan across all domain
//! modules with an O(1) match on the first path segment under `/api/v4/`,
//! `/api/`, or non-`/api/` namespaces while preserving exact module precedence
//! for every endpoint. Each matched arm returns a boxed future so only the
//! selected domain handler's state machine is allocated, preventing giant
//! union stack frames in debug builds.

use super::*;
use crate::auth::AuthContext;
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use std::future::Future;
use std::pin::Pin;

type DispatchFuture<'a> = Pin<Box<dyn Future<Output = Option<Response<BoxBody>>> + Send + 'a>>;

/// Bundled HTTP request context passed through internal route dispatch.
pub(crate) struct RouteRequest<'a> {
    pub(crate) method: &'a Method,
    pub(crate) path: &'a str,
    pub(crate) query: Option<&'a str>,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) body: &'a [u8],
    pub(crate) peer_ip: Option<std::net::IpAddr>,
    pub(crate) principal: Option<&'a AuthContext>,
    pub(crate) request_id: &'a str,
    pub(crate) request_started_at_ms: i64,
}

#[inline]
fn first_segment(rest: &str) -> &str {
    rest.split('/').next().unwrap_or("")
}

/// Maximum request body bytes collected for a claimed mutation route.
/// Multipart uploads have a 32 MiB ceiling. Bridge polls include their
/// protocol payload budgets in addition to ordinary JSON framing.
pub(super) fn max_mutation_body_bytes(method: &Method, path: &str) -> usize {
    if *method == Method::POST && path == "/api/browser/poll" {
        return tofu_browser::bridge::MAX_POLL_BODY_BYTES;
    }
    if *method == Method::POST && path == "/api/desktop/poll" {
        return crate::MAX_NATIVE_JSON_BODY_BYTES
            + crate::desktop_domain::config::poll_output_byte_budget();
    }
    if (*method == Method::POST
        && matches!(
            path,
            "/api/v4/media/attachments"
                | "/api/v4/media/attachments/archive"
                | "/api/v4/media/generations"
                | "/api/v4/knowledge/documents"
                | "/api/v4/skills/install"
                | "/api/v4/slides/import-template"
                | "/api/v4/project/upload"
                | "/api/v4/project/upload-archive"
                | "/api/v4/audio/transcribe"
                | "/api/paper/upload"
                | "/api/images/upload"
                | "/api/pdf/parse"
                | "/api/pdf/vlm-parse"
                | "/api/doc/parse"
                | "/api/translate/pptx"
        ))
        || (*method == Method::PUT
            && path.starts_with("/api/browser/file-transfers/")
            && path.contains("/chunks/"))
    {
        32 * 1024 * 1024
    } else {
        crate::MAX_NATIVE_JSON_BODY_BYTES
    }
}

/// O(1) first-segment check for whether `NativeRoutes` owns a non-GET/HEAD
/// mutation path natively.
pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    if let Some(v4_rest) = path.strip_prefix("/api/v4/") {
        return match first_segment(v4_rest) {
            "adapter" => adapter::claims_mutation(method, path),
            "agent" => llm_live::claims_mutation(method, path),
            "agents" => {
                swarm::claims_mutation(method, path)
                    || agents::claims_mutation(method, path)
                    || translate_agents_ext::claims_mutation(method, path)
            }
            "artifacts" => artifacts::claims_mutation(method, path),
            "attention" => attention::claims_mutation(method, path),
            "attempts" => conversations_ext::claims_mutation(method, path),
            "audio" => {
                audio::claims_mutation(method, path)
                    || config_surface::claims_mutation(method, path)
            }
            "auth" | "boot" | "meta" | "openapi.json" => meta::claims_mutation(method, path),
            "auth-sources" => auth_sources::claims_mutation(method, path),
            "automations" => automations::claims_mutation(method, path),
            "billing" => billing::claims_mutation(method, path),
            "browser" => browser::claims_mutation(method, path),
            "capabilities" | "system-prompt" | "tools" => {
                capabilities::claims_mutation(method, path)
            }
            "channels" => channels::claims_mutation(method, path),
            "chat" => {
                conversations::claims_mutation(method, path)
                    || conversations_ext::claims_mutation(method, path)
                    || llm_live::claims_mutation(method, path)
            }
            "client" => client_support::claims_mutation(method, path),
            "context" | "owner-memory" | "profile" => user_context::claims_mutation(method, path),
            "conversations" => {
                workspace_checkpoints::claims_mutation(method, path)
                    || workspace_workbench::claims_mutation(method, path)
                    || memory::claims_mutation(method, path)
                    || conversations::claims_mutation(method, path)
                    || conversations_ext::claims_mutation(method, path)
                    || turn_review::claims_mutation(method, path)
            }
            "cost-experiments" | "experiments" | "network" | "server-config" => {
                server_config::claims_mutation(method, path)
            }
            "credentials" | "keys" => credentials::claims_mutation(method, path),
            "daily-report" => daily_report::claims_mutation(method, path),
            "database" => {
                config_surface::claims_mutation(method, path)
                    || database_panel::claims_mutation(method, path)
            }
            "desktop" => {
                devices::claims_mutation(method, path)
                    || mcp_media_ext::claims_mutation(method, path)
            }
            "devices" => devices::claims_mutation(method, path),
            "dispatch" => dispatch::claims_mutation(method, path),
            "features" | "feishu" | "private-hosts" => {
                config_surface::claims_mutation(method, path)
            }
            "folders" => folders::claims_mutation(method, path),
            "images" => {
                llm_live::claims_mutation(method, path) || uploads::claims_mutation(method, path)
            }
            "knowledge" => {
                knowledge::claims_mutation(method, path)
                    || mcp_media_ext::claims_mutation(method, path)
            }
            "licensing" => licensing::claims_mutation(method, path),
            "logs" | "messages" | "text" => logs::claims_mutation(method, path),
            "mcp" => {
                mcp::claims_mutation(method, path) || mcp_media_ext::claims_mutation(method, path)
            }
            "media" => {
                media_generations::claims_mutation(method, path)
                    || media::claims_mutation(method, path)
                    || mcp_media_ext::claims_mutation(method, path)
            }
            "memory" => memory::claims_mutation(method, path),
            "mobile" => mobile::claims_mutation(method, path),
            "model-intelligence" => model_intelligence::claims_mutation(method, path),
            "model-routing" | "providers" => {
                providers::claims_mutation(method, path)
                    || providers_ext::claims_mutation(method, path)
            }
            "motion" => motion::claims_mutation(method, path),
            "myday" => myday::claims_mutation(method, path),
            "oauth" => {
                oauth::claims_mutation(method, path) || oauth_ext::claims_mutation(method, path)
            }
            "orchestrations" => {
                orchestrations::claims_mutation(method, path)
                    || orchestrations_ext::claims_mutation(method, path)
            }
            "paper" => {
                paper::claims_mutation(method, path)
                    || paper_builds_ext::claims_mutation(method, path)
                    || paper_pipeline::claims_mutation(method, path)
            }
            "paper-folders" => paper::claims_mutation(method, path),
            "pdf" => uploads::claims_mutation(method, path),
            "pricing" => pricing::claims_mutation(method, path),
            "project" => {
                project_workspace::claims_mutation(method, path)
                    || projects::claims_mutation(method, path)
            }
            "projects" => {
                projects::claims_mutation(method, path) || paper::claims_mutation(method, path)
            }
            "proof" => proof::claims_mutation(method, path),
            "research" => research_ext::claims_mutation(method, path),
            "resources" => {
                resources_hub::claims_mutation(method, path)
                    || public_pages::claims_mutation(method, path)
                    || colab::claims_mutation(method, path)
                    || gdrive::claims_mutation(method, path)
                    || remote_access::claims_mutation(method, path)
                    || devices::claims_mutation(method, path)
            }
            "router" => router::claims_mutation(method, path),
            "scheduler" | "timer" => scheduler::claims_mutation(method, path),
            "site-packs" => site_packs::claims_mutation(method, path),
            "skills" => skills::claims_mutation(method, path),
            "slides" => slides::claims_mutation(method, path),
            "swarm" => swarm::claims_mutation(method, path),
            "tasks" => tasks::claims_mutation(method, path) || proof::claims_mutation(method, path),
            "trading" => {
                trading_replay_jobs::claims_mutation(method, path)
                    || trading_price_snapshots::claims_mutation(method, path)
                    || trading_cash::claims_mutation(method, path)
                    || trading_holdings_clear::claims_mutation(method, path)
                    || trading_holdings_write::claims_mutation(method, path)
                    || trading_reconcile::claims_mutation(method, path)
            }
            "translate" => translate_agents_ext::claims_mutation(method, path),
            "update" => {
                config_surface::claims_mutation(method, path)
                    || database_panel::claims_mutation(method, path)
                    || update::claims_mutation(method, path)
            }
            "users" => users::claims_mutation(method, path),
            "videos" => {
                media::claims_mutation(method, path)
                    || video_upload::is_video_upload_path(method, path)
            }
            "webhooks" => webhooks::claims_mutation(method, path),
            _ => false,
        };
    }

    if let Some(api_rest) = path.strip_prefix("/api/") {
        return match first_segment(api_rest) {
            "browser" => {
                browser::claims_mutation(method, path) || non_v4::claims_mutation(method, path)
            }
            "desktop" => {
                devices::claims_mutation(method, path) || non_v4::claims_mutation(method, path)
            }
            "paper" => paper_pipeline::claims_mutation(method, path),
            "client-error" | "doc" | "images" | "oauth" | "openapi.refresh" | "pdf" | "push"
            | "translate" => non_v4::claims_mutation(method, path),
            _ => false,
        };
    }

    if path.starts_with("/v1/") {
        return compat_llm::claims_mutation(method, path);
    }
    if path == "/mcp" {
        return mcp_server::claims_mutation(method, path);
    }

    false
}

/// Dispatch an HTTP request to its owning native domain module using O(1)
/// first-segment prefix routing.
pub(super) async fn dispatch(
    routes: &NativeRoutes,
    req: &RouteRequest<'_>,
) -> Option<Response<BoxBody>> {
    // Durable roles expose the orchestration ID. Ephemeral role aliases
    // retain the same owner-only scope as their orchestration entry.
    let tenant_labeled = req.principal.is_some_and(|auth| auth.tenant_id.is_some());
    if orchestrations_ext::task_alias_id(req.path).is_some_and(|task| {
        orchestrations_ext::hides_text_role_task_alias(&task, tenant_labeled)
            || (tenant_labeled && tofu_contracts::headless_client_sqlite::is_task_id(&task))
    }) {
        return Some(v4_not_found(
            req.method,
            "Task not found",
            req.path,
            req.request_id,
        ));
    }

    if let Some(v4_rest) = req.path.strip_prefix("/api/v4/") {
        return dispatch_v4(routes, req, first_segment(v4_rest))?.await;
    }
    if let Some(api_rest) = req.path.strip_prefix("/api/") {
        return dispatch_api_non_v4(routes, req, first_segment(api_rest))?.await;
    }
    dispatch_non_api(routes, req).await
}

fn dispatch_v4<'a>(
    routes: &'a NativeRoutes,
    req: &'a RouteRequest<'a>,
    segment: &str,
) -> Option<DispatchFuture<'a>> {
    let m = req.method;
    let p = req.path;
    let q = req.query;
    let h = req.headers;
    let b = req.body;
    let peer = req.peer_ip;
    let auth = req.principal;
    let rid = req.request_id;
    let started_ms = req.request_started_at_ms;

    match segment {
        "activity" => Some(Box::pin(activity::handle(routes, m, p, h, auth, rid))),
        "adapter" => Some(Box::pin(adapter::handle(routes, m, p, q, h, b, auth, rid))),
        "agent" => Some(Box::pin(llm_live::handle(routes, m, p, h, b, auth, rid))),
        "agents" => Some(Box::pin(async move {
            if let Some(resp) = swarm::handle(routes, m, p, q, h, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = translate_agents_ext::handle(routes, m, p, h, b, auth, rid).await {
                return Some(resp);
            }
            agents::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "artifacts" => Some(Box::pin(artifacts::handle(
            routes, m, p, q, h, b, auth, rid,
        ))),
        "attention" => Some(Box::pin(attention::handle(
            routes, m, p, h, b, peer, auth, rid,
        ))),
        "attempts" => Some(Box::pin(conversations_ext::handle(
            routes, m, p, q, h, b, auth, rid, started_ms,
        ))),
        "audio" => Some(Box::pin(async move {
            if let Some(resp) = config_surface::handle(routes, m, p, q, h, b, peer, auth, rid).await
            {
                return Some(resp);
            }
            audio::handle(routes, m, p, h, b, auth, rid).await
        })),
        "auth" | "boot" | "meta" | "openapi.json" => {
            Some(Box::pin(meta::handle(routes, m, p, h, b, auth, rid)))
        }
        "auth-sources" => Some(Box::pin(auth_sources::handle(
            routes, m, p, q, h, b, auth, rid,
        ))),
        "automations" => Some(Box::pin(automations::handle(
            routes, m, p, q, h, b, auth, rid,
        ))),
        "billing" => Some(Box::pin(billing::handle(routes, m, p, q, h, b, auth, rid))),
        "bootstrap" => Some(Box::pin(bootstrap::handle(
            routes, m, p, q, h, auth, rid, started_ms,
        ))),
        "browser" => Some(Box::pin(browser::handle(
            routes, m, p, q, h, b, peer, auth, rid,
        ))),
        "capabilities" | "system-prompt" | "tools" => Some(Box::pin(capabilities::handle(
            routes, m, p, q, h, auth, rid,
        ))),
        "channels" => Some(Box::pin(channels::handle(routes, m, p, q, h, b, auth, rid))),
        "chat" => Some(Box::pin(async move {
            if let Some(resp) = conversations::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) =
                conversations_ext::handle(routes, m, p, q, h, b, auth, rid, started_ms).await
            {
                return Some(resp);
            }
            llm_live::handle(routes, m, p, h, b, auth, rid).await
        })),
        "client" => Some(Box::pin(client_support::handle(
            routes, m, p, h, b, auth, rid,
        ))),
        "context" | "owner-memory" | "profile" => Some(Box::pin(user_context::handle(
            routes, m, p, q, h, b, auth, rid,
        ))),
        "conversations" => Some(Box::pin(async move {
            if let Some(resp) =
                workspace_checkpoints::handle(routes, m, p, q, h, b, auth, rid).await
            {
                return Some(resp);
            }
            if let Some(resp) = workspace_workbench::handle(routes, m, p, q, h, b, auth, rid).await
            {
                return Some(resp);
            }
            if let Some(resp) = memory::handle(routes, m, p, q, h, b, peer, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = model_routing::handle(routes, m, p, q, h, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = conversations::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) =
                conversations_ext::handle(routes, m, p, q, h, b, auth, rid, started_ms).await
            {
                return Some(resp);
            }
            turn_review::handle(routes, m, p, h, b, auth, rid).await
        })),
        "cost-experiments" | "experiments" | "network" | "server-config" => Some(Box::pin(
            server_config::handle(routes, m, p, q, h, b, auth, rid),
        )),
        "credentials" | "keys" => {
            Some(Box::pin(credentials::handle(routes, m, p, h, b, auth, rid)))
        }
        "daily-report" => Some(Box::pin(daily_report::handle(
            routes, m, p, h, b, auth, rid,
        ))),
        "database" => Some(Box::pin(async move {
            if let Some(resp) = config_surface::handle(routes, m, p, q, h, b, peer, auth, rid).await
            {
                return Some(resp);
            }
            database_panel::handle(routes, m, p, h, b, peer, auth, rid).await
        })),
        "desktop" => Some(Box::pin(async move {
            if let Some(resp) = devices::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            mcp_media_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "devices" => Some(Box::pin(devices::handle(routes, m, p, q, h, b, auth, rid))),
        "dispatch" => Some(Box::pin(dispatch::handle(routes, m, p, h, b, auth, rid))),
        "features" | "feishu" | "private-hosts" => Some(Box::pin(config_surface::handle(
            routes, m, p, q, h, b, peer, auth, rid,
        ))),
        "folders" => Some(Box::pin(folders::handle(routes, m, p, h, b, auth, rid))),
        "images" => Some(Box::pin(async move {
            if let Some(resp) = uploads::handle(routes, m, p, q, h, auth, rid).await {
                return Some(resp);
            }
            llm_live::handle(routes, m, p, h, b, auth, rid).await
        })),
        "knowledge" => Some(Box::pin(async move {
            if let Some(resp) = knowledge::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            mcp_media_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "licensing" => Some(Box::pin(licensing::handle(
            routes, m, p, q, h, b, auth, rid,
        ))),
        "local-serve" => Some(Box::pin(local_serve::handle(routes, m, p, q, h, auth, rid))),
        "logs" | "messages" | "text" => {
            Some(Box::pin(logs::handle(routes, m, p, q, h, b, auth, rid)))
        }
        "mcp" => Some(Box::pin(async move {
            if let Some(resp) = mcp::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            mcp_media_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "media" => Some(Box::pin(async move {
            if let Some(resp) = media_generations::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = media::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            mcp_media_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "memory" => Some(Box::pin(memory::handle(
            routes, m, p, q, h, b, peer, auth, rid,
        ))),
        "mobile" => Some(Box::pin(mobile::handle(
            routes, m, p, q, h, b, peer, auth, rid,
        ))),
        "model-intelligence" => Some(Box::pin(model_intelligence::handle(
            routes, m, p, h, b, auth, rid,
        ))),
        "model-routing" | "providers" => Some(Box::pin(async move {
            if let Some(resp) = model_routing::handle(routes, m, p, q, h, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = providers::handle(routes, m, p, h, b, auth, rid).await {
                return Some(resp);
            }
            providers_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "motion" => Some(Box::pin(motion::handle(routes, m, p, q, h, b, auth, rid))),
        "myday" => Some(Box::pin(myday::handle(routes, m, p, h, b, auth, rid))),
        "oauth" => Some(Box::pin(async move {
            if let Some(resp) = oauth::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = oauth_ext::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            oauth_accounts::handle(routes, m, p, q, h, auth, rid).await
        })),
        "orchestrations" => Some(Box::pin(async move {
            if let Some(resp) = orchestrations_ext::poll_completed(routes, m, p, q, auth, rid).await
            {
                return Some(resp);
            }
            if let Some(resp) = orchestrations::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            orchestrations_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "paper" => Some(Box::pin(async move {
            if let Some(resp) = paper::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = paper_builds_ext::handle(routes, m, p, h, b, auth, rid).await {
                return Some(resp);
            }
            paper_pipeline::handle(routes, m, p, h, b, auth, rid).await
        })),
        "paper-folders" => Some(Box::pin(paper::handle(routes, m, p, q, h, b, auth, rid))),
        "pdf" => Some(Box::pin(uploads::handle(routes, m, p, q, h, auth, rid))),
        "pricing" => Some(Box::pin(pricing::handle(routes, m, p, h, auth, rid))),
        "project" => Some(Box::pin(async move {
            if let Some(resp) = project_workspace::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            projects::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "projects" => Some(Box::pin(async move {
            if let Some(resp) = paper::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            projects::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "proof" => Some(Box::pin(proof::handle(routes, m, p, h, b, auth, rid))),
        "research" => Some(Box::pin(async move {
            if let Some(resp) = research::handle(routes, m, p, q, h, auth, rid).await {
                return Some(resp);
            }
            research_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "resources" => Some(Box::pin(async move {
            if let Some(resp) = resources_hub::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = public_pages::handle_api(routes, m, p, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = colab::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = gdrive::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if let Some(resp) = remote_access::handle(routes, m, p, h, b, auth, rid).await {
                return Some(resp);
            }
            devices::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "router" => Some(Box::pin(router::handle(
            routes, m, p, q, h, b, peer, auth, rid,
        ))),
        "scheduler" | "timer" => Some(Box::pin(scheduler::handle(routes, m, p, q, h, auth, rid))),
        "site-packs" => Some(Box::pin(site_packs::handle(routes, m, p, h, b, auth, rid))),
        "skills" => Some(Box::pin(skills::handle(routes, m, p, q, h, b, auth, rid))),
        "slides" => Some(Box::pin(slides::handle(routes, m, p, q, h, b, auth, rid))),
        "swarm" => Some(Box::pin(swarm::handle(routes, m, p, q, h, auth, rid))),
        "tasks" => Some(Box::pin(async move {
            if let Some(resp) = tasks::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            proof::handle(routes, m, p, h, b, auth, rid).await
        })),
        "trading" => Some(Box::pin(dispatch_v4_trading(routes, req))),
        "translate" => Some(Box::pin(async move {
            if let Some(resp) = translate::handle(routes, m, p, h, auth, rid).await {
                return Some(resp);
            }
            translate_agents_ext::handle(routes, m, p, h, b, auth, rid).await
        })),
        "update" => Some(Box::pin(async move {
            if let Some(resp) = config_surface::handle(routes, m, p, q, h, b, peer, auth, rid).await
            {
                return Some(resp);
            }
            if let Some(resp) = database_panel::handle(routes, m, p, h, b, peer, auth, rid).await {
                return Some(resp);
            }
            update::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "usage" => Some(Box::pin(usage::handle(routes, m, p, q, h, auth, rid))),
        "users" => Some(Box::pin(users::handle(routes, m, p, q, h, b, auth, rid))),
        "videos" => Some(Box::pin(async move {
            if let Some(resp) = media::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if video_upload::is_video_upload_path(m, p) {
                return Some(
                    video_upload::handle_buffered_video_upload(routes, m, p, h, b, auth, rid).await,
                );
            }
            None
        })),
        "webhooks" => Some(Box::pin(webhooks::handle(routes, m, p, q, h, b, auth, rid))),
        _ => None,
    }
}

async fn dispatch_v4_trading(
    routes: &NativeRoutes,
    req: &RouteRequest<'_>,
) -> Option<Response<BoxBody>> {
    let m = req.method;
    let p = req.path;
    let q = req.query;
    let h = req.headers;
    let b = req.body;
    let auth = req.principal;
    let rid = req.request_id;

    if let Some(resp) = trading_reconcile::handle(routes, m, p, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_cash::handle(routes, m, p, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_holdings_clear::handle(routes, m, p, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_holdings_write::handle(routes, m, p, q, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_holdings::handle(routes, m, p, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_transactions::handle(routes, m, p, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_asset_search::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_market_coverage::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_provider_history::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_nav_history::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_replay_jobs::handle(routes, m, p, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_price_snapshots::handle(routes, m, p, h, b, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_strategy_archive::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    if let Some(resp) = trading_sim_archive::handle(routes, m, p, q, auth, rid).await {
        return Some(resp);
    }
    trading_replays::handle(routes, m, p, q, auth, rid).await
}

fn dispatch_api_non_v4<'a>(
    routes: &'a NativeRoutes,
    req: &'a RouteRequest<'a>,
    segment: &str,
) -> Option<DispatchFuture<'a>> {
    let m = req.method;
    let p = req.path;
    let q = req.query;
    let h = req.headers;
    let b = req.body;
    let peer = req.peer_ip;
    let auth = req.principal;
    let rid = req.request_id;

    match segment {
        "v1" | "v3" => Some(Box::pin(pages::handle(routes, m, p, h, rid))),
        "browser" => Some(Box::pin(async move {
            if let Some(resp) = browser::handle(routes, m, p, q, h, b, peer, auth, rid).await {
                return Some(resp);
            }
            non_v4::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "desktop" => Some(Box::pin(async move {
            if let Some(resp) = devices::handle(routes, m, p, q, h, b, auth, rid).await {
                return Some(resp);
            }
            if *m == Method::POST && p == "/api/desktop/pair" {
                return Some(devices::pairing_redeem::handle(routes, m, h, b, peer, rid).await);
            }
            non_v4::handle(routes, m, p, q, h, b, auth, rid).await
        })),
        "paper" => Some(Box::pin(paper_pipeline::handle(
            routes, m, p, h, b, auth, rid,
        ))),
        "artifacts" | "client-error" | "doc" | "docs" | "health" | "images" | "oauth"
        | "openapi.json" | "openapi.refresh" | "openapi.yaml" | "pdf" | "push" | "ready"
        | "redoc" | "response-assets" | "response-surfaces" | "translate" | "videos" => {
            Some(Box::pin(non_v4::handle(routes, m, p, q, h, b, auth, rid)))
        }
        _ => None,
    }
}

fn dispatch_non_api<'a>(routes: &'a NativeRoutes, req: &'a RouteRequest<'a>) -> DispatchFuture<'a> {
    let m = req.method;
    let p = req.path;
    let q = req.query;
    let h = req.headers;
    let b = req.body;
    let auth = req.principal;
    let rid = req.request_id;

    if p.starts_with("/v1/") {
        return Box::pin(compat_llm::handle(routes, m, p, h, b, auth, rid));
    }
    if p.starts_with("/public/pages/") {
        return Box::pin(public_pages::handle_public(routes, m, p));
    }
    if p == "/mcp" {
        return Box::pin(mcp_server::handle(routes, m, p, q, h, b, auth, rid));
    }
    if p == "/metrics" || p.starts_with("/health/") {
        return Box::pin(non_v4::handle(routes, m, p, q, h, b, auth, rid));
    }
    Box::pin(pages::handle(routes, m, p, h, rid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::StatusCode;
    use serde_json::{json, Map, Value};
    use std::sync::Arc;

    struct DummyStorage;

    impl ApiStoragePort for DummyStorage {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn first_segment_dispatch_routes_across_v4_api_and_non_api_domains() {
        let routes = NativeRoutes::with_store(Arc::new(DummyStorage));
        let headers = HeaderMap::new();

        // /api/v4/ domains
        let meta_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/meta",
                None,
                &headers,
                Bytes::new(),
                None,
                "r1",
            )
            .await
            .expect("/api/v4/meta handled");
        assert_eq!(meta_resp.status(), StatusCode::OK);

        let folders_unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/folders",
                None,
                &headers,
                Bytes::new(),
                None,
                "r2",
            )
            .await
            .expect("/api/v4/folders handled");
        assert_eq!(folders_unauth.status(), StatusCode::UNAUTHORIZED);

        let trading_unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/trading/holdings",
                None,
                &headers,
                Bytes::new(),
                None,
                "r3",
            )
            .await
            .expect("/api/v4/trading/holdings handled");
        assert_eq!(trading_unauth.status(), StatusCode::UNAUTHORIZED);

        let paper_unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/paper/review/venues",
                None,
                &headers,
                Bytes::new(),
                None,
                "r4",
            )
            .await
            .expect("/api/v4/paper/review/venues handled");
        assert_eq!(paper_unauth.status(), StatusCode::UNAUTHORIZED);

        let dispatch_unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/dispatch/quota",
                None,
                &headers,
                Bytes::new(),
                None,
                "r5",
            )
            .await
            .expect("/api/v4/dispatch/quota handled");
        assert_eq!(dispatch_unauth.status(), StatusCode::UNAUTHORIZED);

        // /api/ non-v4 & retired major gate
        let retired_v1 = routes
            .handle(
                &Method::GET,
                "/api/v1/meta",
                None,
                &headers,
                Bytes::new(),
                None,
                "r6",
            )
            .await
            .expect("/api/v1/meta handled");
        assert_eq!(retired_v1.status(), StatusCode::UPGRADE_REQUIRED);

        let retired_v3 = routes
            .handle(
                &Method::GET,
                "/api/v3/ping",
                None,
                &headers,
                Bytes::new(),
                None,
                "r7",
            )
            .await
            .expect("/api/v3/ping handled");
        assert_eq!(retired_v3.status(), StatusCode::UPGRADE_REQUIRED);

        let health = routes
            .handle(
                &Method::GET,
                "/api/health",
                None,
                &headers,
                Bytes::new(),
                None,
                "r8",
            )
            .await
            .expect("/api/health handled");
        assert_eq!(health.status(), StatusCode::OK);

        // Non-/api/ domains (/health/*, /v1/*, pages)
        let live = routes
            .handle(
                &Method::GET,
                "/health/live",
                None,
                &headers,
                Bytes::new(),
                None,
                "r9",
            )
            .await
            .expect("/health/live handled");
        assert_eq!(live.status(), StatusCode::OK);

        let compat_unauth = routes
            .handle(
                &Method::GET,
                "/v1/models",
                None,
                &headers,
                Bytes::new(),
                None,
                "r10",
            )
            .await
            .expect("/v1/models handled");
        assert_eq!(compat_unauth.status(), StatusCode::UNAUTHORIZED);

        let favicon = routes
            .handle(
                &Method::GET,
                "/favicon.svg",
                None,
                &headers,
                Bytes::new(),
                None,
                "r11",
            )
            .await
            .expect("/favicon.svg handled");
        assert_eq!(favicon.status(), StatusCode::OK);

        // Unowned path returns None cleanly without scanning all 91 modules
        let unknown = routes
            .handle(
                &Method::GET,
                "/api/v4/nonexistent-domain/probe",
                None,
                &headers,
                Bytes::new(),
                None,
                "r12",
            )
            .await;
        assert!(unknown.is_none());
    }

    #[test]
    fn claims_mutation_matches_across_v4_api_and_v1_namespaces() {
        assert!(claims_mutation(&Method::POST, "/api/v4/folders"));
        assert!(claims_mutation(
            &Method::POST,
            "/api/v4/dispatch/key-override"
        ));
        assert!(claims_mutation(&Method::POST, "/api/v4/videos/upload"));
        assert!(claims_mutation(&Method::POST, "/api/v4/trading/cash"));
        assert!(claims_mutation(&Method::POST, "/api/browser/poll"));
        assert!(claims_mutation(&Method::POST, "/api/desktop/pair"));
        assert!(claims_mutation(&Method::POST, "/api/desktop/public-page"));
        assert!(claims_mutation(&Method::POST, "/api/paper/upload"));
        assert!(claims_mutation(&Method::POST, "/v1/chat/completions"));
        assert!(!claims_mutation(&Method::GET, "/api/v4/folders"));
        assert!(!claims_mutation(&Method::POST, "/api/v4/nonexistent/path"));
    }
}
