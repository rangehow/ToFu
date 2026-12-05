//! Read-only placement advice from the same live Home that admits resource use.

use super::public_page::{public_route_requirement, resolve_command_http};
use super::workspace_file::WorkspaceCommandTarget;
use super::{build_inventory, load_config, now_millis, NativeRoutes};
use crate::routes::devices::registered_resource_node_link;
use serde_json::{json, Map, Value};
use std::io;
use tofu_resource_fabric::{
    changes::PublicWebReview,
    command_services::CommandServices,
    error::{codes, FabricError, Result},
    network::{http_service, tcp_service, NetworkPlacementMode, NetworkTopology},
    placement_advice::{self, AdviceRequest, SharedRouteAdvice, SharedRouteTarget},
    Inventory,
};

impl NativeRoutes {
    pub(crate) async fn advise_resource_placement(
        &self,
        owner: i64,
        mut request: AdviceRequest,
    ) -> Result<Value> {
        let unavailable = || {
            FabricError::new(
                codes::NO_CANDIDATE,
                "The Home resource inventory is unavailable.",
            )
        };
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let inventory = build_inventory(self, owner, &config)
            .await
            .map_err(|_| unavailable())?
            .map_err(|detail| unavailable().with_reason(detail))?;
        let now = now_millis() as f64 / 1000.0;
        let Some(alternatives) = request.take_workspace_alternatives(&inventory, now)? else {
            return self.advise_one_placement(owner, &inventory, &config, request, now).await;
        };

        let mut pending_review = None;
        let mut reasons = alternatives.unresolved;
        for address in alternatives.addresses {
            let candidate = request.for_workspace_candidate(address.clone());
            match self.advise_one_placement(owner, &inventory, &config, candidate, now).await {
                Ok(plan) if plan["execution"].get("run_command").is_some() => return Ok(plan),
                Ok(plan) if alternatives.may_review => {
                    pending_review.get_or_insert(plan);
                }
                Ok(_) => reasons.push(format!("{address}: an owner approval is required")),
                Err(error) => reasons.push(format!("{address}: {error}")),
            }
        }
        if let Some(plan) = pending_review {
            return Ok(plan);
        }
        let message = if reasons.is_empty() {
            "No registered workspace currently has usable execution access."
        } else {
            "No workspace candidate can currently run a command with all the requested requirements."
        };
        Err(FabricError::new(codes::NO_CANDIDATE, message).with_reasons(reasons))
    }

    async fn advise_one_placement(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        request: AdviceRequest,
        now: f64,
    ) -> Result<Value> {
        let mut advice = placement_advice::advise(inventory, request, now)?;
        if let Some(command) = advice.command {
            let (target, approval) = self
                .workspace_command_target(
                    owner,
                    inventory,
                    config,
                    &command.cwd,
                    &command.services,
                    now,
                    false,
                )
                .await
                .map_err(command_refusal)?;
            if let WorkspaceCommandTarget::Local(path) = &target {
                self.open_home_workspace(inventory, path).await.map_err(command_refusal)?;
            }
            let service_reviews = self.command_service_reviews(
                owner, inventory, config, &target, &command.services,
            ).await?;
            if let Some(approval) = approval {
                let mut requirement = approval.refusal();
                requirement["state"] = json!("approval_required");
                advice.summary["execution"] = requirement;
            } else if service_reviews.is_empty() {
                advice.summary["execution"]["run_command"] = command.arguments();
            }
            if !service_reviews.is_empty() {
                let execution = &mut advice.summary["execution"];
                execution["state"] = json!("approval_required");
                execution["service_reviews"] = json!(service_reviews.iter().map(PublicWebReview::advice).collect::<Vec<_>>());
            }
        }
        if let Some(route) = advice.shared_route {
            let network = self
                .advise_shared_route(owner, inventory, config, route)
                .await?;
            if network["state"] == "approval_required" {
                if let Some(execution) = advice.summary.get_mut("execution").and_then(Value::as_object_mut) {
                    execution.remove("run_command");
                }
            }
            advice.summary["network"] = network;
        }
        Ok(advice.summary)
    }

    pub(super) async fn command_service_reviews(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        target: &WorkspaceCommandTarget,
        services: &CommandServices,
    ) -> Result<Vec<PublicWebReview>> {
        let mut tcp = services.service_ids();
        let (node, link, http) = match target {
            WorkspaceCommandTarget::Local(path) => {
                let http = resolve_command_http(config, &path.node_id, &tcp).map_err(command_refusal)?;
                (&path.node_id, None, http)
            }
            WorkspaceCommandTarget::Paired { path, link, http } => (&path.node_id, Some(link), http.clone()),
        };
        let source = link.map(|link| (node, link.credential.as_str()));
        tcp.retain(|id| !http.contains(id));
        self.check_command_http(owner, source, http).await.map_err(command_refusal)?;
        if !tcp.is_empty() {
            self.check_tcp_service_placement(owner, link, node, config, &tcp).await?;
        }
        let pages = services.web().map(|(_, page)| page.clone()).collect();
        self.command_web_reviews(owner, source, pages, config, Some(inventory)).await.map_err(command_refusal)
    }

    async fn advise_shared_route(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        route: SharedRouteAdvice,
    ) -> Result<Value> {
        let SharedRouteAdvice { consumer, target } = route;
        let link = if consumer == inventory.home.node_id {
            None
        } else {
            let link = registered_resource_node_link(self, owner, "", consumer.as_str())
                .await
                .map_err(|_| network_unavailable("The workspace node's pairing is unavailable."))?
                .ok_or_else(|| {
                    network_unavailable(format!("{consumer} has no active pairing with Home."))
                })?;
            Some(link)
        };
        let source = link.as_ref().map(|link| (&consumer, link.credential.as_str()));
        let route_error = |error: io::Error| network_unavailable(error.to_string());
        let (address, provider, protocol) = match target {
            SharedRouteTarget::PublicPage(page) => {
                let Some(provider) = self.command_web_provider_in_config(owner, source, &page, config).await
                    .map_err(|_| network_unavailable("The shared webpage inventory is unavailable."))?
                else {
                    let now = now_millis() as f64 / 1000.0;
                    let topology = NetworkTopology::build(inventory, now)?;
                    return public_route_requirement(config, &inventory.home.node_id, &consumer, &page, &topology, now)
                        .map(|review| review.advice());
                };
                (page.target().to_owned(), provider, page.protocol().to_owned())
            }
            SharedRouteTarget::NamedService(id) => {
                let address = http_service::address(&id);
                let http = resolve_command_http(config, &consumer, &[id.clone()].into())
                    .map_err(command_refusal)?;
                if http.contains(&id) {
                    let (provider, service) = self.command_http_provider(owner, source, &id)
                        .await.map_err(route_error)?;
                    (address, provider, service.protocol().to_owned())
                } else {
                    let current = self.live_tcp_inventory(owner, link.as_ref(), &consumer, config, |candidate| {
                        candidate == &id
                    }).await.map_err(|_| network_unavailable("The TCP service inventory is unavailable."))?;
                    let now = now_millis() as f64 / 1000.0;
                    let (provider, _, _) = current.as_ref()
                        .and_then(|(inventory, _)| tcp_service::place_tcp_service(inventory, &consumer, &id, now))
                        .ok_or_else(|| {
                            network_unavailable(format!("No currently eligible route from {consumer} to {address}."))
                        })?;
                    (address, provider, "tcp".to_owned())
                }
            }
        };
        Ok(json!({
            "mode": NetworkPlacementMode::ServiceRelay,
            "consumer": consumer,
            "provider": provider,
            "target": address,
            "protocol": protocol,
        }))
    }
}

fn network_unavailable(message: impl Into<String>) -> FabricError {
    FabricError::new(codes::NETWORK_UNAVAILABLE, message)
}

fn command_refusal(error: io::Error) -> FabricError {
    if let Some(fabric) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<FabricError>())
    {
        return fabric.clone();
    }
    let code = match error.kind() {
        io::ErrorKind::PermissionDenied => codes::UNAUTHORIZED,
        io::ErrorKind::Unsupported | io::ErrorKind::NotConnected => codes::NO_ACCESS_PATH,
        _ => codes::NO_CANDIDATE,
    };
    FabricError::new(code, error.to_string())
}
