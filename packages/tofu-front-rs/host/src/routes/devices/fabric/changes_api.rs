//! Owner review and replayable settlement for resource change drafts.

mod colab_allocation;
mod command_access;
mod model_endpoint;
mod oci_service;
mod review_origin;
mod service_endpoint;
#[cfg(unix)]
mod workspace_migration;

use super::{
    build_inventory, integrity_err, list_node_records, load_config, owner, read_observation,
    write_config_command, NativeRoutes, RouteStorageError,
};
use crate::auth::AuthContext;
use crate::routes::{
    parse_json_body, random_hex, require_owner_id, tenant_id_str, v4_bad_request, v4_forbidden,
    v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};
use tofu_resource_fabric::changes::{
    change_key, select_paired_node, ChangeIntent, ChangeRecord, DraftRequest,
    NamedServiceMoveRequest, PairedWorkspaceRequest, PairedWorkspaceReview, Settlement, NAMESPACE,
};

struct ReviewRequest<'a> {
    pub method: &'a Method,
    pub path: &'a str,
    pub request_id: &'a str,
}

async fn read_change(
    routes: &NativeRoutes,
    owner: u64,
    id: &str,
) -> Result<Option<(ChangeRecord, i64)>, RouteStorageError> {
    if !tofu_resource_fabric::changes::valid_change_id(id) {
        return Ok(None);
    }
    let mut query = Map::new();
    query.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    query.insert("key".to_owned(), Value::String(change_key(owner, id)));
    query.insert("user_id".to_owned(), Value::from(owner));
    let row = routes.query("record.get", query).await?;
    if row.is_null() {
        return Ok(None);
    }
    let record: ChangeRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| integrity_err("Invalid resource change record"))?;
    if record.owner != owner || record.id != id || record.base_revision < 0 {
        return Err(integrity_err(
            "Resource change record does not match its owner or identity",
        ));
    }
    let version = row["version"]
        .as_i64()
        .filter(|revision| *revision > 0)
        .ok_or_else(|| integrity_err("Invalid resource change revision"))?;
    Ok(Some((record, version)))
}

async fn write_change(
    routes: &NativeRoutes,
    record: &ChangeRecord,
    version: i64,
) -> Result<i64, RouteStorageError> {
    let mut request = Map::new();
    request.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    request.insert(
        "key".to_owned(),
        Value::String(change_key(record.owner, &record.id)),
    );
    request.insert("user_id".to_owned(), Value::from(record.owner));
    request.insert(
        "value".to_owned(),
        serde_json::to_value(record)
            .map_err(|_| integrity_err("Could not serialize resource change record"))?,
    );
    request.insert("expected_version".to_owned(), Value::from(version));
    let command = random_hex(16).map_err(integrity_err)?;
    let receipt = routes
        .command(
            "record.put",
            request,
            Some(format!("resource-change-transition:{command}")),
        )
        .await?;
    receipt["version"]
        .as_i64()
        .ok_or_else(|| integrity_err("Resource change has no persistence receipt"))
}

fn response(
    method: &Method,
    path: &str,
    request_id: &str,
    record: &ChangeRecord,
    can_confirm: bool,
    status: StatusCode,
) -> Response<BoxBody> {
    match record.view(can_confirm) {
        Ok(value) => v4_json_response(method, status, &value, request_id),
        Err(detail) => v4_storage_problem(method, &integrity_err(detail), path, request_id, false),
    }
}

fn may_view(principal: Option<&AuthContext>) -> Option<i64> {
    require_owner_id(principal.filter(|context| context.has_scope("capabilities")))
}

async fn paired_workspace_intent(
    routes: &NativeRoutes,
    owner: i64,
    request: &PairedWorkspaceRequest,
) -> Result<
    tofu_resource_fabric::error::Result<(ChangeIntent, PairedWorkspaceReview)>,
    RouteStorageError,
> {
    let nodes = list_node_records(routes, owner).await?;
    let active = nodes.iter().filter(|node| node["state"] == "active");
    let candidates = active.clone().filter_map(|node| {
        let id = node["nodeId"].as_str()?;
        let name = node["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        Some((id, name))
    });
    let (id, name) = match request.select_node(candidates) {
        Ok(selected) => selected,
        Err(error) => return Ok(Err(error)),
    };
    let credential = active
        .filter(|node| node["nodeId"] == id)
        .find_map(|node| node["credentialId"].as_str())
        .unwrap_or_default();
    let observation = read_observation(routes, owner, id).await?;
    let now = crate::routes::now_millis() as f64 / 1000.0;
    Ok(request.resolve(
        id,
        name,
        credential,
        observation.as_ref().map(|(observed, _)| observed),
        now,
    ))
}

async fn named_service_move(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: &serde_json::Map<String, Value>,
    request: NamedServiceMoveRequest,
) -> Result<Result<ChangeIntent, String>, RouteStorageError> {
    let nodes = list_node_records(routes, owner).await?;
    let candidates = nodes
        .iter()
        .filter(|node| {
            node.get("state").and_then(Value::as_str) == Some("active")
                && node
                    .get("tenantId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    == tenant
        })
        .filter_map(|node| {
            let id = node.get("nodeId").and_then(Value::as_str)?;
            let name = node
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some((id, name))
        });
    let (id, name) = match select_paired_node(&request.destination_node, candidates) {
        Ok(node) => node,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let credential = nodes
        .iter()
        .find(|node| node.get("nodeId").and_then(Value::as_str) == Some(id))
        .and_then(|node| node.get("credentialId").and_then(Value::as_str))
        .unwrap_or_default();
    let observation = read_observation(routes, owner, id).await?;
    let now = crate::routes::now_millis() as f64 / 1000.0;
    Ok(request
        .resolve(
            config,
            (id, name, credential),
            observation.as_ref().map(|(value, _)| value),
            now,
        )
        .map(|plan| ChangeIntent::MoveNamedService { plan }))
}

async fn check_named_service_consumer(
    _routes: &NativeRoutes,
    _owner: i64,
    tenant: &str,
    _consumer: &tofu_resource_fabric::NodeId,
) -> Result<(), String> {
    if !cfg!(target_os = "linux") || !tenant.is_empty() {
        return Err(
            "Extending named command service access requires a personal Linux Home.".into(),
        );
    }
    #[cfg(target_os = "linux")]
    if crate::routes::devices::registered_resource_node_link(
        _routes,
        _owner,
        tenant,
        _consumer.as_str(),
    )
    .await
    .map_err(|_| "The paired node could not be verified.")?
    .is_some()
    {
        return Ok(());
    }
    Err("The recipient must still have an active pairing with this Home.".into())
}

async fn extend_named_service_access(
    _routes: &NativeRoutes,
    _owner: i64,
    tenant: &str,
    existing: serde_json::Map<String, Value>,
    plan: &tofu_resource_fabric::changes::NamedServiceAccess,
) -> Result<Result<serde_json::Map<String, Value>, String>, RouteStorageError> {
    if !cfg!(target_os = "linux") || !tenant.is_empty() {
        return Ok(Err(
            "Extending named command service access requires a personal Linux Home.".into(),
        ));
    }
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let candidate = match plan.apply(existing, now) {
        Ok(candidate) => candidate,
        Err(message) => return Ok(Err(message)),
    };
    #[cfg(target_os = "linux")]
    {
        let Some(link) = crate::routes::devices::registered_resource_node_link(
            _routes,
            _owner,
            tenant,
            plan.request.consumer.as_str(),
        )
        .await?
        else {
            return Ok(Err(
                "The recipient must still have an active pairing with this Home.".into(),
            ));
        };
        if !_routes
            .named_access_extension_ready(_owner, &link, plan, &candidate, None)
            .await?
        {
            return Ok(Err(
                "No currently eligible route to the approved endpoint for this paired node.".into(),
            ));
        }
    }
    Ok(Ok(candidate))
}

pub(in crate::routes::devices) async fn create(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user) = may_view(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut value = match parse_json_body(body, headers, true, true, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let origin =
        match review_origin::ReviewOrigin::take(user as u64, &tenant_id_str(principal), &mut value)
        {
            Ok(origin) => origin,
            Err(message) => return v4_bad_request(method, &message, path, request_id),
        };
    let request =
        match DraftRequest::parse(&Value::Object(value), "Invalid resource change request.") {
            Ok(request) => request,
            Err(message) => return v4_bad_request(method, &message, path, request_id),
        };
    if let DraftRequest::Exact(intent) = &request {
        if let Err(message) = intent.preview() {
            return v4_bad_request(method, &message, path, request_id);
        }
    }
    let anchored_id = if let Some(origin) = origin {
        if !matches!(
            &request,
            DraftRequest::ApproveCommandAccess(_)
                | DraftRequest::ShareNamedService(_)
                | DraftRequest::ExtendNamedServiceAccess(_)
                | DraftRequest::Exact(
                    ChangeIntent::EnableWorkspaceExecution { .. }
                        | ChangeIntent::SharePublicPage { .. }
                        | ChangeIntent::SharePublicPageFromSite { .. }
                )
                | DraftRequest::Exact(ChangeIntent::SetPublicWebAudience {
                    scope: tofu_resource_fabric::network::public_page::PublicWebScope::Page,
                    paired_nodes: true,
                    ..
                })
        ) && !matches!(&request, DraftRequest::MoveWorkspace(selection) if selection.placement_digest.is_some())
        {
            return v4_bad_request(method, "Tool-round reviews are for resource access prerequisites and preflighted workspace moves.", path, request_id);
        }
        match origin.open(routes, user as u64).await {
            Ok(Ok(review_origin::ReviewSlot::Existing(record))) => {
                return response(
                    method,
                    path,
                    request_id,
                    &record,
                    owner(principal).is_some(),
                    StatusCode::OK,
                )
            }
            Ok(Ok(review_origin::ReviewSlot::Create(id))) => Some(id),
            Ok(Err(message)) => return v4_bad_request(method, &message, path, request_id),
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    } else {
        None
    };
    let (config, base_revision) = if request.needs_config() {
        match load_config(routes, user).await {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    } else {
        (serde_json::Map::new(), 0)
    };
    let (intent, workspace_move_review, paired_workspace_review, named_service_request) =
        match request {
            DraftRequest::Exact(intent) => (intent, None, None, None),
            DraftRequest::ApproveCommandAccess(requests) => match command_access::resolve(
                routes,
                user,
                &tenant_id_str(principal),
                &config,
                requests,
            )
            .await
            {
                Ok(Ok(intent)) => (intent, None, None, None),
                Ok(Err(message)) => return v4_bad_request(method, &message, path, request_id),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            },
            DraftRequest::MoveNamedService(request) => match Box::pin(named_service_move(
                routes,
                user,
                &tenant_id_str(principal),
                &config,
                request,
            ))
            .await
            {
                Ok(Ok(intent)) => (intent, None, None, None),
                Ok(Err(detail)) => return v4_bad_request(method, &detail, path, request_id),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            },
            DraftRequest::ShareNamedService(request) => {
                let providers = match super::public_page::available_web_providers(
                    routes,
                    user,
                    &tenant_id_str(principal),
                    None,
                )
                .await
                {
                    Ok(providers) => providers,
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                };
                let now = crate::routes::now_millis() as f64 / 1000.0;
                match super::public_page::resolve_named_service_review(
                    routes, &request, &providers, now,
                ) {
                    Ok(intent) => (intent, None, None, Some(request)),
                    Err(message) => return v4_bad_request(method, &message, path, request_id),
                }
            }
            DraftRequest::ExtendNamedServiceAccess(request) => {
                if let Err(message) = check_named_service_consumer(
                    routes,
                    user,
                    &tenant_id_str(principal),
                    &request.consumer,
                )
                .await
                {
                    return v4_bad_request(method, &message, path, request_id);
                }
                let now = crate::routes::now_millis() as f64 / 1000.0;
                match request.resolve(&config, now) {
                    Ok(plan) => (
                        ChangeIntent::ExtendNamedServiceAccess { plan },
                        None,
                        None,
                        None,
                    ),
                    Err(message) => return v4_bad_request(method, &message, path, request_id),
                }
            }
            DraftRequest::RegisterPairedWorkspace(request) => {
                match paired_workspace_intent(routes, user, &request).await {
                    Ok(Ok((intent, review))) => (intent, None, Some(review), None),
                    Ok(Err(error)) => {
                        return v4_bad_request(method, &error.to_string(), path, request_id)
                    }
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                }
            }
            DraftRequest::MoveWorkspace(selection) => {
                let inventory = match build_inventory(routes, user, &config).await {
                    Ok(Ok(inventory)) => inventory,
                    Ok(Err(detail)) => return v4_bad_request(method, &detail, path, request_id),
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                };
                let now = crate::routes::now_millis() as f64 / 1000.0;
                match selection.resolve(&inventory, now) {
                    Ok((intent, review)) => (intent, Some(review), None, None),
                    Err(error) => {
                        return v4_bad_request(method, &error.to_string(), path, request_id)
                    }
                }
            }
        };
    if let Err(message) = intent.validate_workspace_requirements_change(&config) {
        return v4_bad_request(method, &message, path, request_id);
    }
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let execution_review = match &workspace_move_review {
        Some(review) => review.destination_execution_review(&config, now),
        None => intent.review_workspace_execution(&config, now),
    };
    let workspace_execution_review = match execution_review {
        Ok(review) => review,
        Err(message) => return v4_bad_request(method, &message, path, request_id),
    };
    let id = match anchored_id.as_ref() {
        Some(id) => id.clone(),
        None => match random_hex(16) {
            Ok(suffix) => format!("rch-{suffix}"),
            Err(message) => {
                return v4_storage_problem(method, &integrity_err(message), path, request_id, false)
            }
        },
    };
    let record = ChangeRecord {
        owner: user as u64,
        id,
        base_revision,
        conversation_id: None,
        intent,
        workspace_move_review,
        paired_workspace_review,
        workspace_execution_review,
        named_service_request,
        settlement: Settlement::AwaitingConfirmation,
    };
    match write_change(routes, &record, 0).await {
        Ok(_) => response(
            method,
            path,
            request_id,
            &record,
            owner(principal).is_some(),
            StatusCode::CREATED,
        ),
        Err(error) if anchored_id.is_some() && error.code == "database_conflict" => {
            match read_change(routes, user as u64, &record.id).await {
                Ok(Some((saved, _))) => response(
                    method,
                    path,
                    request_id,
                    &saved,
                    owner(principal).is_some(),
                    StatusCode::OK,
                ),
                Ok(None) => v4_storage_problem(method, &error, path, request_id, false),
                Err(read_error) => v4_storage_problem(method, &read_error, path, request_id, false),
            }
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

pub(in crate::routes::devices) async fn prepare(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(principal) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = owner(Some(principal)) else {
        return v4_forbidden(
            method,
            "Preparing this resource change requires administrator access.",
            path,
            request_id,
        );
    };
    let (record, version) = match read_change(routes, owner as u64, id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return v4_not_found(method, "Resource change not found.", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let request = ReviewRequest {
        method,
        path,
        request_id,
    };
    if record.intent.uses_model_routing() {
        return model_endpoint::prepare(
            routes,
            &request,
            &tenant_id_str(Some(principal)),
            record,
            version,
        )
        .await;
    }
    colab_allocation::prepare(routes, &request, owner, record, version).await
}

pub(in crate::routes::devices) async fn view(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user) = may_view(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    match read_change(routes, user as u64, id).await {
        Ok(Some((record, _))) if model_endpoint::in_tenant(&record, &tenant_id_str(principal)) => {
            response(
                method,
                path,
                request_id,
                &record,
                owner(principal).is_some(),
                StatusCode::OK,
            )
        }
        Ok(_) => v4_not_found(method, "Resource change not found.", path, request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

pub(in crate::routes::devices) async fn confirm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    id: &str,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(principal) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = owner(Some(principal)) else {
        return v4_forbidden(
            method,
            "Resource changes require the administrator's confirmation.",
            path,
            request_id,
        );
    };
    let missing = || v4_not_found(method, "Resource change not found.", path, request_id);
    let storage =
        |error: RouteStorageError| v4_storage_problem(method, &error, path, request_id, false);
    let (mut record, mut version) = match read_change(routes, owner as u64, id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return missing(),
        Err(error) => return storage(error),
    };
    if matches!(&record.intent, ChangeIntent::DeployOciService { .. }) {
        return oci_service::confirm(
            routes,
            &ReviewRequest {
                method,
                path,
                request_id,
            },
            &principal.key_id,
            record,
            version,
        )
        .await;
    }
    if record.intent.uses_model_routing() {
        return model_endpoint::confirm(
            routes,
            &ReviewRequest {
                method,
                path,
                request_id,
            },
            &tenant_id_str(Some(principal)),
            &principal.key_id,
            record,
            version,
        )
        .await;
    }
    if matches!(&record.intent, ChangeIntent::PrepareColab { .. }) {
        return colab_allocation::confirm(
            routes,
            &ReviewRequest {
                method,
                path,
                request_id,
            },
            &principal.key_id,
            record,
            version,
        )
        .await;
    }
    if matches!(
        &record.intent,
        ChangeIntent::MoveWorkspace { .. } | ChangeIntent::RollbackWorkspace { .. }
    ) {
        if record.settlement == Settlement::AwaitingConfirmation
            && record
                .workspace_move_review
                .as_ref()
                .is_some_and(|review| review.selection.workspace_exec)
            && !serde_json::from_slice::<Value>(body)
                .is_ok_and(|value| value["workspace_exec"] == true)
        {
            return v4_bad_request(
                method,
                "Confirm the reviewed command execution permission on the destination.",
                path,
                request_id,
            );
        }
        #[cfg(unix)]
        {
            return workspace_migration::confirm(
                routes,
                &ReviewRequest {
                    method,
                    path,
                    request_id,
                },
                principal,
                record,
            )
            .await;
        }
        #[cfg(not(unix))]
        return v4_bad_request(
            method,
            "Workspace migration requires a Unix Home.",
            path,
            request_id,
        );
    }
    if matches!(
        &record.intent,
        ChangeIntent::MoveService { .. } | ChangeIntent::RollbackService { .. }
    ) {
        return service_endpoint::confirm(
            routes,
            &ReviewRequest {
                method,
                path,
                request_id,
            },
            &principal.key_id,
            record,
            version,
        )
        .await;
    }
    if record.settlement == Settlement::AwaitingConfirmation {
        if record.intent.follows_public_web_delegation()
            && !serde_json::from_slice::<Value>(body).is_ok_and(|value| {
                value
                    .get("follow_delegated_providers")
                    .and_then(Value::as_bool)
                    == Some(true)
            })
        {
            return v4_bad_request(
                method,
                "Confirm the reviewed scope for current and future delegated providers.",
                path,
                request_id,
            );
        }
        let (existing, revision) = match load_config(routes, owner).await {
            Ok(pair) => pair,
            Err(error) => return storage(error),
        };
        record.settlement = if revision != record.base_revision {
            Settlement::RevisionChanged { revision }
        } else {
            if let ChangeIntent::RegisterWorkspace {
                workspace_root,
                workspace_write,
                native,
                ..
            } = &record.intent
            {
                match command_access::verify_workspace(
                    routes,
                    owner,
                    workspace_root.trim(),
                    native.as_ref(),
                    *workspace_write,
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(message)) => return v4_bad_request(method, &message, path, request_id),
                    Err(error) => return storage(error),
                }
            }
            let default_trust_file = if record.intent.needs_default_known_hosts() {
                let default_path = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".ssh/known_hosts"))
                    .and_then(|path| path.into_os_string().into_string().ok());
                let Some(default_path) = default_path else {
                    return v4_bad_request(
                        method,
                        "Provide an absolute path to the Home's SSH trust file.",
                        path,
                        request_id,
                    );
                };
                default_path
            } else {
                String::new()
            };
            let tenant = tenant_id_str(Some(principal));
            let candidate = match &record.intent {
                ChangeIntent::MoveNamedService { plan } => match Box::pin(
                    super::public_page::verify_named_service_move(routes, owner, &tenant, plan),
                )
                .await
                {
                    Ok(Ok(now)) => plan.apply(existing, now),
                    Ok(Err(message)) => Err(message),
                    Err(error) => return storage(error),
                },
                ChangeIntent::ApproveCommandAccess { review } => {
                    match command_access::stage_group(routes, owner, &tenant, existing, review)
                        .await
                    {
                        Ok(candidate) => candidate,
                        Err(error) => return storage(error),
                    }
                }
                ChangeIntent::ExtendNamedServiceAccess { .. }
                | ChangeIntent::ShareTcpService { .. }
                | ChangeIntent::ShareHttpService { .. }
                | ChangeIntent::SharePublicPage { .. }
                | ChangeIntent::SharePublicPageFromSite { .. }
                | ChangeIntent::SharePublicSite { .. }
                | ChangeIntent::SetPublicWebAudience { .. }
                | ChangeIntent::EnableWorkspaceExecution { .. } => match command_access::stage(
                    routes,
                    owner,
                    &tenant,
                    existing,
                    &record.intent,
                    record.workspace_execution_review.as_ref(),
                )
                .await
                {
                    Ok(candidate) => candidate,
                    Err(error) => return storage(error),
                },
                _ => record.intent.next_config(existing, &default_trust_file),
            };
            let candidate = match candidate {
                Ok(candidate) => candidate,
                Err(message) => return v4_bad_request(method, &message, path, request_id),
            };
            match build_inventory(routes, owner, &candidate).await {
                Ok(Ok(_)) => {}
                Ok(Err(message)) => return v4_bad_request(method, &message, path, request_id),
                Err(error) => return storage(error),
            }
            Settlement::Applying {
                approver: principal.key_id.clone(),
                config: candidate,
            }
        };
        match write_change(routes, &record, version).await {
            Ok(next) => version = next,
            Err(error) if error.code == "database_conflict" => {
                // The first successful CAS owns the immutable approval and
                // exact payload. Concurrent confirmations read and reuse it.
                match read_change(routes, owner as u64, id).await {
                    Ok(Some(pair)) => (record, version) = pair,
                    Ok(None) => return missing(),
                    Err(error) => return storage(error),
                }
            }
            Err(error) => return storage(error),
        }
    }
    if let Settlement::Applying { approver, config } = &record.settlement {
        let command_id = format!("resource-change-apply:{}:{}", record.owner, record.id);
        record.settlement =
            match write_config_command(routes, owner, config, record.base_revision, command_id)
                .await
            {
                Ok(revision) => Settlement::Applied {
                    approver: approver.clone(),
                    revision,
                },
                // A prior effect whose receipt is unavailable may still have
                // committed. Preserve uncertainty instead of widening or replaying
                // against a newer resource configuration.
                Err(error) if error.code == "database_conflict" => {
                    Settlement::NeedsReconciliation {
                        approver: approver.clone(),
                    }
                }
                Err(error) => return storage(error),
            };
        match write_change(routes, &record, version).await {
            Ok(_) => {}
            Err(error) if error.code == "database_conflict" => {
                match read_change(routes, owner as u64, id).await {
                    Ok(Some((current, _))) => record = current,
                    Ok(None) => return missing(),
                    Err(error) => return storage(error),
                }
            }
            Err(error) => return storage(error),
        }
    }
    response(method, path, request_id, &record, true, StatusCode::OK)
}
