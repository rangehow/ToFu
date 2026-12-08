//! Resolve and stage command prerequisites using the standalone grant checks.
//! The caller owns the single configuration CAS and replayable settlement.

#[cfg(unix)]
use super::super::tcp;
use super::super::{
    integrity_err, public_page, verify_native_workspace, NativeRoutes, RouteStorageError,
};
use super::{check_named_service_consumer, extend_named_service_access};
use crate::routes::now_millis;
use serde_json::{Map, Value};
use tofu_resource_fabric::changes::{
    ChangeIntent, CommandAccessItem, CommandAccessReview, DraftRequest, NativeShare,
    WorkspaceExecutionReview,
};

pub(super) async fn resolve(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: &Map<String, Value>,
    requests: Vec<DraftRequest>,
) -> Result<Result<ChangeIntent, String>, RouteStorageError> {
    let now = now_millis() as f64 / 1000.0;
    let mut providers = None;
    let mut items = Vec::with_capacity(requests.len());
    for request in requests {
        let intent = match request {
            DraftRequest::Exact(intent) => Ok(intent),
            DraftRequest::ShareNamedService(request) => {
                let providers = match &mut providers {
                    Some(providers) => providers,
                    None => providers.insert(
                        public_page::available_web_providers(routes, owner, tenant, None).await?,
                    ),
                };
                public_page::resolve_named_service_review(routes, &request, providers, now)
            }
            DraftRequest::ExtendNamedServiceAccess(request) => {
                if let Err(message) =
                    check_named_service_consumer(routes, owner, tenant, &request.consumer).await
                {
                    return Ok(Err(message));
                }
                request
                    .resolve(config, now)
                    .map(|plan| ChangeIntent::ExtendNamedServiceAccess { plan })
            }
            _ => {
                return Ok(Err(
                    "Only command access prerequisites can be grouped.".into()
                ))
            }
        };
        let intent = match intent {
            Ok(intent) => intent,
            Err(message) => return Ok(Err(message)),
        };
        if let Err(message) = intent.preview() {
            return Ok(Err(message));
        }
        let workspace_execution_review = match intent.review_workspace_execution(config, now) {
            Ok(review) => review,
            Err(message) => return Ok(Err(message)),
        };
        items.push(CommandAccessItem {
            intent,
            workspace_execution_review,
        });
    }
    Ok(CommandAccessReview::new(items).map(|review| ChangeIntent::ApproveCommandAccess { review }))
}

pub(super) async fn verify_workspace(
    routes: &NativeRoutes,
    owner: i64,
    path: &str,
    native: Option<&NativeShare>,
    write: bool,
) -> Result<Result<(), String>, RouteStorageError> {
    if let Some(share) = native {
        return verify_native_workspace(routes, owner, share, path, write).await;
    }
    let root = path.to_owned();
    let data = routes.data_dir();
    tokio::task::spawn_blocking(move || {
        let path = std::path::Path::new(&root);
        let resolved = path
            .canonicalize()
            .map_err(|_| "Choose an existing Home directory.")?;
        let protected = data
            .canonicalize()
            .map_err(|_| "Home server storage could not be verified.")?;
        if resolved != path || !resolved.is_dir() {
            return Err("Choose the canonical path of an existing Home directory.".into());
        }
        if resolved.starts_with(&protected) || protected.starts_with(&resolved) {
            return Err("The workspace directory overlaps Home server storage.".into());
        }
        Ok(())
    })
    .await
    .map_err(|_| integrity_err("The Home workspace verification worker stopped."))
}

pub(super) async fn stage(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: Map<String, Value>,
    intent: &ChangeIntent,
    workspace_review: Option<&WorkspaceExecutionReview>,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    match intent {
        ChangeIntent::ExtendNamedServiceAccess { plan } => {
            extend_named_service_access(routes, owner, tenant, config, plan).await
        }
        ChangeIntent::ShareHttpService {
            service_id,
            endpoint,
            paired_nodes,
        } => {
            public_page::approve_http_service(
                routes,
                owner,
                tenant,
                config,
                service_id,
                endpoint,
                *paired_nodes,
            )
            .await
        }
        #[cfg(unix)]
        ChangeIntent::ShareTcpService {
            service_id,
            endpoint,
            audience,
        } => {
            tcp::approve(
                routes, owner, tenant, &config, service_id, endpoint, *audience,
            )
            .await
        }
        #[cfg(not(unix))]
        ChangeIntent::ShareTcpService { .. } => {
            Ok(Err("TCP forwarding requires a POSIX Home.".into()))
        }
        ChangeIntent::SharePublicPage { .. } | ChangeIntent::SharePublicSite { .. } => {
            public_page::approve_web_share(routes, owner, tenant, config, intent).await
        }
        ChangeIntent::SharePublicPageFromSite {
            endpoint,
            follow_delegated_providers,
        } => {
            if !cfg!(target_os = "linux") || !tenant.is_empty() {
                return Ok(Err(
                    "Shared page reading requires a personal Home on Linux.".into(),
                ));
            }
            let home = tofu_resource_fabric::NodeId::parse("home").expect("stable Home identity");
            Ok(tofu_resource_fabric::changes::share_public_page_from_site(
                config,
                endpoint,
                &home,
                *follow_delegated_providers,
                now_millis() as f64 / 1000.0,
            ))
        }
        ChangeIntent::SetPublicWebAudience {
            endpoint,
            scope,
            paired_nodes,
        } => {
            if !cfg!(target_os = "linux") || !tenant.is_empty() {
                return Ok(Err(
                    "Shared page reading requires a personal Home on Linux.".into(),
                ));
            }
            let home = tofu_resource_fabric::NodeId::parse("home").expect("stable Home identity");
            Ok(
                tofu_resource_fabric::changes::parse_public_web_share(endpoint, *scope).and_then(
                    |share| {
                        tofu_resource_fabric::changes::set_public_web_audience(
                            config,
                            &share,
                            &home,
                            *paired_nodes,
                            now_millis() as f64 / 1000.0,
                        )
                    },
                ),
            )
        }
        ChangeIntent::EnableWorkspaceExecution { .. } => {
            let Some(review) = workspace_review else {
                return Ok(Err("The workspace execution review is missing.".into()));
            };
            if let Err(message) = verify_workspace(
                routes,
                owner,
                &review.path,
                review.native_share().as_ref(),
                true,
            )
            .await?
            {
                return Ok(Err(message));
            }
            Ok(review.apply(config, now_millis() as f64 / 1000.0))
        }
        _ => Ok(Err(
            "This change is not a command access prerequisite.".into()
        )),
    }
}

pub(super) async fn stage_group(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    mut config: Map<String, Value>,
    review: &CommandAccessReview,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    let items = match review.items() {
        Ok(items) => items,
        Err(message) => return Ok(Err(message)),
    };
    for item in items {
        match stage(
            routes,
            owner,
            tenant,
            config,
            &item.intent,
            item.workspace_execution_review.as_ref(),
        )
        .await?
        {
            Ok(candidate) => config = candidate,
            Err(message) => return Ok(Err(message)),
        }
    }
    Ok(Ok(config))
}
