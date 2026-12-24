//! Admission for named TCP services offered by paired providers.

use super::{
    load_config, now_millis,
    public_page::{offered_providers, LiveBindings},
    registered, NativeRoutes, RouteStorageError,
};
use crate::{
    auth::AuthContext,
    routes::{
        desktop_workspace::{Link, TcpAdmission},
        json_bytes_response, require_owner_id, tenant_id_str, v4_bad_request, v4_forbidden,
        v4_not_found, v4_storage_problem, v4_unauthorized,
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
    Inventory, NodeId, ServiceId,
};

pub(super) async fn approve(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    config: &Map<String, Value>,
    id: &ServiceId,
    endpoint: &str,
    audience: tcp_service::Audience,
) -> Result<Result<Map<String, Value>, String>, RouteStorageError> {
    if !tenant.is_empty() {
        return Ok(Err("TCP service sharing requires a personal Home.".into()));
    }
    if audience.includes_home_commands() && !cfg!(target_os = "linux") {
        return Ok(Err(
            "TCP access for Home commands requires a personal Linux Home.".into(),
        ));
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
        audience,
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
    match routes
        .connect_tcp_service(owner, Some(consumer), &request.service_id)
        .await
    {
        Ok(Some(admission)) => match admission.serve_paired() {
            Ok(streams) => json_bytes_response(
                method,
                StatusCode::OK,
                serde_json::to_vec(&streams).expect("TCP stream IDs serialize"),
                Some("no-store"),
                &[],
            ),
            Err(_) => unavailable(),
        },
        Ok(None) => unavailable(),
        Err(error) => storage(&error),
    }
}

impl NativeRoutes {
    pub(in crate::routes) async fn connect_tcp_service(
        &self,
        owner: i64,
        consumer: Option<Link>,
        id: &ServiceId,
    ) -> Result<Option<TcpAdmission>, RouteStorageError> {
        let tenant = consumer.as_ref().map_or("", |link| link.tenant.as_str());
        let home = NodeId::parse("home").expect("stable Home identity");
        let consumer_id = match &consumer {
            Some(link) => match NodeId::parse(&link.node) {
                Ok(node) => node,
                Err(_) => return Ok(None),
            },
            None => home.clone(),
        };
        let (config, revision) = load_config(self, owner).await?;
        let Some((mut inventory, mut providers)) = self
            .live_tcp_inventory(
                owner,
                consumer.as_ref(),
                &consumer_id,
                &config,
                |candidate| candidate == id,
                None,
            )
            .await?
        else {
            return Ok(None);
        };
        loop {
            let now = now_millis() as f64 / 1000.0;
            let Some((provider, service, grant)) =
                network::tcp_service::place_tcp_service(&inventory, &consumer_id, id, now)
            else {
                return Ok(None);
            };
            let Some((_, credential)) = providers.remove(&provider) else {
                return Ok(None);
            };
            let provider_link = Link {
                owner,
                tenant: tenant.into(),
                node: provider.to_string(),
                credential,
            };
            let Ok(admission) = self.workspace_bridge.prepare_tcp(
                provider_link,
                consumer.clone(),
                grant.clone(),
                revision,
            ) else {
                return Ok(None);
            };
            // Committed changes now observe the pending session. A revision
            // change between selection and registration wins this admission.
            let (_, current) = load_config(self, owner).await?;
            if current != revision {
                return Ok(None);
            }
            if admission
                .connect_provider(&self.desktop_commands, service.target())
                .await
                .is_ok()
            {
                return Ok(Some(admission));
            }
            // No client bytes entered this failure, so another approved
            // provider can establish the connection without replay.
            inventory
                .network_exports
                .retain(|export| export.provider_node_id != provider);
        }
    }

    pub(super) async fn live_tcp_inventory(
        &self,
        owner: i64,
        consumer: Option<&Link>,
        consumer_id: &NodeId,
        config: &Map<String, Value>,
        includes: impl Fn(&ServiceId) -> bool,
        evidence: Option<&super::public_page::EgressEvidence>,
    ) -> Result<Option<(Inventory, LiveBindings)>, RouteStorageError> {
        let tenant = consumer.map_or("", |link| link.tenant.as_str());
        let home = NodeId::parse("home").expect("stable Home identity");
        let exports = registered::config_list::<NetworkServiceExport>(config, "network_exports")
            .map_err(super::integrity_err)?
            .into_iter()
            .filter(|export| {
                TcpService::from_export(export).is_some_and(|service| includes(service.id()))
                    && tcp_service::allows_consumer(export, consumer_id, &home)
            })
            .collect::<Vec<_>>();
        if exports.is_empty() {
            return Ok(None);
        }
        let source = consumer
            .as_ref()
            .map(|link| (consumer_id, link.credential.as_str()));
        let Some((mut inventory, mut providers)) = self
            .egress_provider_inventory(owner, tenant, source, exports, evidence)
            .await?
        else {
            return Ok(None);
        };
        providers.retain(|_, (binding, _)| {
            self.desktop_commands
                .web_feature_available(binding, tcp_service::FEATURE)
        });
        inventory
            .network_exports
            .retain(|export| providers.contains_key(&export.provider_node_id));
        Ok(Some((inventory, providers)))
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn check_tcp_service_placement(
        &self,
        owner: i64,
        consumer: Option<&Link>,
        consumer_id: &NodeId,
        config: &Map<String, Value>,
        ids: &std::collections::BTreeSet<ServiceId>,
        evidence: Option<&super::public_page::EgressEvidence>,
    ) -> tofu_resource_fabric::error::Result<()> {
        use tofu_resource_fabric::error::{codes, FabricError};
        let current = self
            .live_tcp_inventory(
                owner,
                consumer,
                consumer_id,
                config,
                |id| ids.contains(id),
                evidence,
            )
            .await
            .map_err(|_| {
                FabricError::new(
                    codes::NETWORK_UNAVAILABLE,
                    "The TCP service inventory is unavailable.",
                )
            })?;
        let now = now_millis() as f64 / 1000.0;
        let topology = current.as_ref().and_then(|(inventory, _)| {
            tofu_resource_fabric::network::NetworkTopology::build(inventory, now).ok()
        });
        for id in ids {
            if !current
                .as_ref()
                .zip(topology.as_ref())
                .is_some_and(|((inventory, _), topology)| {
                    tcp_service::place_tcp_service_with_topology(
                        inventory,
                        topology,
                        consumer_id,
                        id,
                        now,
                        |_| true,
                    )
                    .is_some()
                })
            {
                return Err(missing_tcp_route(consumer_id, id));
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn relay_home_command_tcp(
        &self,
        owner: i64,
        id: &ServiceId,
        socket: tokio::net::TcpStream,
    ) {
        if let Ok(Some(admission)) = self.connect_tcp_service(owner, None, id).await {
            admission.serve_home(socket).await;
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn authorize_home_command_services(
        &self,
        owner: i64,
        ids: &[ServiceId],
    ) -> std::io::Result<()> {
        let home = NodeId::parse("home").expect("stable Home identity");
        let (config, _) = load_config(self, owner)
            .await
            .map_err(|_| std::io::Error::other("Home service permissions are unavailable."))?;
        authorize_command_services(&config, &home, ids.iter())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn missing_tcp_route(
    consumer: &NodeId,
    id: &ServiceId,
) -> tofu_resource_fabric::error::FabricError {
    tofu_resource_fabric::error::FabricError::new(
        tofu_resource_fabric::error::codes::NETWORK_UNAVAILABLE,
        format!(
            "No currently eligible route from {consumer} to {}.",
            address(id)
        ),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn authorize_command_services<'a>(
    config: &Map<String, Value>,
    consumer: &NodeId,
    ids: impl IntoIterator<Item = &'a ServiceId>,
) -> std::io::Result<()> {
    let home = NodeId::parse("home").expect("stable Home identity");
    let exports = registered::config_list::<NetworkServiceExport>(config, "network_exports")
        .map_err(|_| std::io::Error::other("TCP service permissions are unavailable."))?;
    let now = now_millis() as f64 / 1000.0;
    let allowed: std::collections::BTreeSet<_> = exports
        .iter()
        .filter_map(|export| {
            let service = TcpService::from_export(export)?;
            let (permission, _) =
                network::evaluate_export_permission(export, &home, consumer, None, None, &[], now);
            (permission.effective
                && export.data_policy.allowed_environments.is_empty()
                && export
                    .data_policy
                    .permits(network::DataClassification::Internal, true))
            .then(|| service.id().clone())
        })
        .collect();
    if let Some(id) = ids.into_iter().find(|id| !allowed.contains(*id)) {
        let audience = if consumer == &home {
            "Home commands".into()
        } else {
            format!("commands on node {consumer}")
        };
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "TCP service {} is not approved for {audience}.",
                address(id)
            ),
        ));
    }
    Ok(())
}

fn invalid_open(method: &Method, request_id: &str) -> Response<BoxBody> {
    v4_bad_request(
        method,
        "Provide the requesting node and the TCP service ID.",
        OPEN_PATH,
        request_id,
    )
}
