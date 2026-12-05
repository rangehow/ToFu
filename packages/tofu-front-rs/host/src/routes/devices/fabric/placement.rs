//! Read-only placement advice from the same live Home that admits resource use.

use super::public_page::resolve_command_http;
use super::workspace_file::WorkspaceCommandTarget;
use super::{build_inventory, load_config, now_millis, NativeRoutes};
use crate::routes::devices::registered_resource_node_link;
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, io};
use tofu_resource_fabric::{
    changes::{public_web_approval, ChangeIntent, PublicWebApproval},
    command_services::CommandServices,
    error::{codes, FabricError, Result},
    network::{http_service, public_page::PublicPage, tcp_service, NetworkPlacementMode, NetworkTopology, ReachabilityState},
    placement_advice::{self, AdviceRequest, SharedRouteAdvice, SharedRouteTarget},
    Inventory, NodeId,
};

enum PublicWebRoute {
    Ready(NodeId),
    Review(Value),
}

impl NativeRoutes {
    pub(crate) async fn advise_resource_placement(
        &self,
        owner: i64,
        request: AdviceRequest,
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
        let mut advice = placement_advice::advise(&inventory, request, now)?;
        if let Some(command) = advice.command {
            let (target, approval) = self
                .workspace_command_target(
                    owner,
                    &inventory,
                    &config,
                    &command.cwd,
                    &command.services,
                    now,
                    false,
                )
                .await
                .map_err(command_refusal)?;
            let service_reviews = self.command_service_reviews(
                owner, &inventory, &config, target, &command.services,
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
                execution["service_reviews"] = json!(service_reviews);
            }
        }
        if let Some(route) = advice.shared_route {
            let network = self
                .advise_shared_route(owner, &inventory, &config, route)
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

    async fn command_service_reviews(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        target: WorkspaceCommandTarget,
        services: &CommandServices,
    ) -> Result<Vec<Value>> {
        let mut tcp = services.service_ids();
        let (node, link, http) = match target {
            WorkspaceCommandTarget::Local(path) => {
                self.open_home_workspace(inventory, &path).await.map_err(command_refusal)?;
                let http = resolve_command_http(config, &path.node_id, &tcp).map_err(command_refusal)?;
                (path.node_id, None, http)
            }
            WorkspaceCommandTarget::Paired { path, link, http } => (path.node_id, Some(link), http),
        };
        let source = link.as_ref().map(|link| (&node, link.credential.as_str()));
        tcp.retain(|id| !http.contains(id));
        self.check_command_http(owner, source, http).await.map_err(command_refusal)?;
        if !tcp.is_empty() {
            self.check_tcp_service_placement(owner, link.as_ref(), &node, config, &tcp).await?;
        }
        let pages: BTreeMap<_, _> = services.web().map(|(_, page)| (page.target(), page)).collect();
        let mut reviews = Vec::new();
        for page in pages.into_values() {
            if let PublicWebRoute::Review(review) = self
                .advise_public_web(owner, inventory, config, &node, source, page).await?
            {
                reviews.push(review);
            }
        }
        Ok(reviews)
    }

    async fn advise_public_web(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        consumer: &NodeId,
        source: Option<(&NodeId, &str)>,
        page: &PublicPage,
    ) -> Result<PublicWebRoute> {
        match self.command_web_provider_in_config(owner, source, page, config).await
            .map_err(|_| network_unavailable("The shared webpage inventory is unavailable."))?
        {
            Some(provider) => Ok(PublicWebRoute::Ready(provider)),
            None => public_route_requirement(inventory, config, consumer, page).map(PublicWebRoute::Review),
        }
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
            SharedRouteTarget::PublicPage(page) => match self
                .advise_public_web(owner, inventory, config, &consumer, source, &page).await?
            {
                PublicWebRoute::Ready(provider) => (page.target().to_owned(), provider, page.protocol().to_owned()),
                PublicWebRoute::Review(review) => return Ok(review),
            },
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

fn public_route_requirement(
    inventory: &Inventory, config: &Map<String, Value>, consumer: &NodeId, page: &PublicPage,
) -> Result<Value> {
    let now = now_millis() as f64 / 1000.0;
    let target = page.target();
    match NetworkTopology::build(inventory, now)?.state(consumer, target, now) {
        ReachabilityState::PolicyDenied => return Err(FabricError::new(
            codes::POLICY_DENIED, format!("Network policy denies {target} from {consumer}."),
        )),
        ReachabilityState::AuthRequired => return Err(FabricError::new(
            codes::AUTH_REQUIRED, format!("The site requires authentication for {target} from {consumer}."),
        )),
        _ => {}
    }
    let home = &inventory.home.node_id;
    let reason = match public_web_approval(config, home, consumer, page, now)
        .map_err(|_| network_unavailable("The shared webpage permissions are unavailable."))?
    {
        PublicWebApproval::Approved => return Err(network_unavailable(format!(
            "The public webpage is approved for {consumer}, but no provider is currently eligible for {target}."
        ))),
        PublicWebApproval::Restricted => return Err(FabricError::new(
            codes::POLICY_DENIED, format!("The configured public webpage export policy denies {target} from {consumer}."),
        )),
        PublicWebApproval::Missing => "share_missing",
        PublicWebApproval::HomeOnly => "paired_audience_missing",
    };
    Ok(json!({
        "state": "approval_required",
        "reason": reason,
        "consumer": consumer,
        "target": target,
        "protocol": page.protocol(),
        "review_request": ChangeIntent::SharePublicPage {
            endpoint: target.into(), paired_nodes: consumer != home, follow_delegated_providers: true,
        },
        "next_action": "Use resource_change with review_request to open the owner review for this public webpage.",
    }))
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
