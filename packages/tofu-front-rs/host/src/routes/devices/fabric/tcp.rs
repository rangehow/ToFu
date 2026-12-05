//! Admission for named TCP services offered by paired providers.

use super::{
    load_config, now_millis, public_page::offered_providers, registered, NativeRoutes,
    RouteStorageError,
};
use crate::{
    auth::AuthContext,
    routes::{
        desktop_workspace::Link, json_bytes_response, require_owner_id, tenant_id_str,
        v4_bad_request, v4_forbidden, v4_not_found, v4_storage_problem, v4_unauthorized,
    },
    BoxBody,
};
use http::{Method, Response, StatusCode};
use serde_json::{Map, Value};
use tofu_resource_fabric::{
    changes,
    network::{
        self,
        http_service::{address, parse_address},
        tcp_service::{self, OpenRequest, TcpService, OPEN_PATH},
        NetworkServiceExport,
    },
    NodeId, ServiceId,
};

pub(super) async fn approve(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: &Map<String, Value>,
    id: &ServiceId,
    endpoint: &str,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    if !tenant.is_empty() {
        return Ok(Err("TCP service sharing requires a personal Home.".into()));
    }
    let service = match changes::parse_tcp_service(id, endpoint) {
        Ok(service) => service,
        Err(error) => return Ok(Err(error)),
    };
    let providers = offered_providers(
        routes,
        owner,
        tenant,
        service.target(),
        tcp_service::PROTOCOL,
        |commands, binding, manifest, now| {
            commands.web_feature_available(binding, tcp_service::FEATURE)
                && service.is_declared_by(manifest, now)
        },
    )
    .await?;
    if providers.is_empty() {
        return Ok(Err(
            "No online paired node offers this TCP endpoint with egress enabled.".into(),
        ));
    }
    let home = NodeId::parse("home").expect("stable Home identity");
    Ok(changes::share_tcp_service(
        config.clone(),
        &service,
        &home,
        providers,
    ))
}

pub(in crate::routes::devices) async fn open(
    routes: &NativeRoutes,
    method: &Method,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some((principal, owner)) = principal
        .and_then(|principal| require_owner_id(Some(principal)).map(|owner| (principal, owner)))
    else {
        return v4_unauthorized(method, OPEN_PATH, request_id);
    };
    let Ok(request) = serde_json::from_slice::<OpenRequest>(body) else {
        return invalid_open(method, request_id);
    };
    if parse_address(&address(&request.service_id)).is_none()
        || NodeId::parse(request.node_id.as_str()).is_err()
    {
        return invalid_open(method, request_id);
    }
    let tenant = tenant_id_str(Some(principal));
    let forbidden = || {
        v4_forbidden(
            method,
            "An active pairing with this Home is required.",
            OPEN_PATH,
            request_id,
        )
    };
    if !tenant.is_empty() || request.node_id.as_str() == "home" {
        return forbidden();
    }
    let unavailable = || {
        v4_not_found(
            method,
            "No authorized online node could open this TCP service.",
            OPEN_PATH,
            request_id,
        )
    };
    let storage = |error| v4_storage_problem(method, error, OPEN_PATH, request_id, false);
    let consumer =
        match super::super::resource_node_link(routes, principal, request.node_id.as_str()).await {
            Ok(Some((link, _))) => link,
            Ok(None) => return forbidden(),
            Err(error) => return storage(&error),
        };
    let (config, revision) = match load_config(routes, owner).await {
        Ok(result) => result,
        Err(error) => return storage(&error),
    };
    let exports = match registered::config_list::<NetworkServiceExport>(&config, "network_exports")
    {
        Ok(exports) => exports
            .into_iter()
            .filter(|export| {
                TcpService::from_export(export)
                    .is_some_and(|service| service.id() == &request.service_id)
                    && export.allows_consumer(&request.node_id)
                    && export.provider_node_id != request.node_id
            })
            .collect(),
        Err(error) => return storage(&super::integrity_err(error)),
    };
    let Some((mut inventory, mut providers)) = (match routes
        .egress_provider_inventory(
            owner,
            &tenant,
            Some((&request.node_id, &consumer.credential)),
            exports,
        )
        .await
    {
        Ok(result) => result,
        Err(error) => return storage(&error),
    }) else {
        return unavailable();
    };
    providers.retain(|_, (binding, _)| {
        routes
            .desktop_commands
            .web_feature_available(binding, tcp_service::FEATURE)
    });
    inventory
        .network_exports
        .retain(|export| providers.contains_key(&export.provider_node_id));
    loop {
        let now = now_millis() as f64 / 1000.0;
        let Some((provider, service, grant)) = network::tcp_service::place_tcp_service(
            &inventory,
            &request.node_id,
            &request.service_id,
            now,
        ) else {
            return unavailable();
        };
        let Some((_, credential)) = providers.remove(&provider) else {
            return unavailable();
        };
        let provider_link = Link {
            owner,
            tenant: tenant.clone(),
            node: provider.to_string(),
            credential,
        };
        let Ok(admission) = routes.workspace_bridge.prepare_tcp(
            provider_link,
            consumer.clone(),
            grant.clone(),
            revision,
        ) else {
            return unavailable();
        };
        // The pending session is now visible to committed grant changes.
        // Recheck so a revocation between placement and reservation wins.
        match load_config(routes, owner).await {
            Ok((_, current)) if current == revision => {}
            Ok(_) => return unavailable(),
            Err(error) => return storage(&error),
        }
        if let Ok(streams) = admission
            .connect(&routes.desktop_commands, service.target())
            .await
        {
            return json_bytes_response(
                method,
                StatusCode::OK,
                serde_json::to_vec(&streams).expect("TCP stream IDs serialize"),
                Some("no-store"),
                &[],
            );
        }
        // No consumer stream IDs were issued, so a new provider can be
        // selected without replaying application data.
        inventory
            .network_exports
            .retain(|export| export.provider_node_id != provider);
    }
}

fn invalid_open(method: &Method, request_id: &str) -> Response<BoxBody> {
    v4_bad_request(
        method,
        "Provide the requesting node and the TCP service ID.",
        OPEN_PATH,
        request_id,
    )
}
