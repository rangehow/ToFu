//! Owner-scoped command network admission and read-only resource placement.

use super::public_page::{
    available_web_providers, live_named_offer_filter, public_route_requirement, EgressEvidence,
};
use super::workspace_file::WorkspaceCommandTarget;
use super::{
    build_inventory_with_egress, capture_inventory, load_config, now_millis, InventoryEvidence,
    NativeRoutes,
};
use crate::routes::devices::registered_resource_node_link;
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, io};
use tofu_resource_fabric::{
    changes::{ChangeIntent, NamedServiceAccess, NamedServiceRequest},
    command_services::CommandServices,
    error::{codes, FabricError, Result},
    joint_placement::check_runtime_requirements,
    migration::{selection::WorkspaceMoveReview, WorkspaceMove},
    native_workspace::EXEC_SERVICES_NAMED_HTTP_VERSION,
    network::{
        http_service, tcp_service, NetworkPlacementMode, NetworkServiceExport, NetworkTopology,
    },
    placement_advice::{
        self, AdviceRequest, SharedRouteAdvice, SharedRouteTarget, WorkspaceMovePlacement,
        WorkspaceMoveRequirements,
    },
    registered::config_list,
    workspace::binding_uri,
    workspace_execution::{CommandServiceReview, CommandServiceReviews, NamedServiceReview},
    Inventory, NodeId, ServiceId,
};

struct MoveEvaluation<'a> {
    owner: i64,
    config: &'a Map<String, Value>,
    observed: &'a InventoryEvidence,
    requirements: &'a WorkspaceMoveRequirements<'a>,
    egress: &'a EgressEvidence,
}

enum MoveReadiness {
    Ready,
    NetworkApproval,
    Unavailable(Vec<String>),
}

pub(super) struct CommandNetworkAdmission {
    pub(super) http: BTreeSet<ServiceId>,
    pub(super) reviews: Vec<CommandServiceReview>,
}

enum NamedTransport {
    Command,
    HttpRead,
}

struct NamedAccess {
    http: BTreeSet<ServiceId>,
    tcp: BTreeSet<ServiceId>,
    pending_http: bool,
    reviews: Vec<CommandServiceReview>,
}

impl NativeRoutes {
    async fn named_access(
        &self,
        owner: i64,
        home: &NodeId,
        consumer: &NodeId,
        config: &Map<String, Value>,
        ids: &BTreeSet<ServiceId>,
        link: Option<&crate::routes::desktop_workspace::Link>,
        evidence: Option<&EgressEvidence>,
        transport: NamedTransport,
    ) -> io::Result<NamedAccess> {
        let empty = NamedAccess {
            http: BTreeSet::new(),
            tcp: BTreeSet::new(),
            pending_http: false,
            reviews: Vec::new(),
        };
        if ids.is_empty() {
            return Ok(empty);
        }
        let exports = config_list::<NetworkServiceExport>(config, "network_exports")
            .map_err(|_| io::Error::other("Command service permissions are unavailable."))?;
        let now = now_millis() as f64 / 1000.0;
        let (http, tcp) =
            CommandServices::approved_named_protocols(ids, &exports, home, consumer, now)?;
        let mut access = NamedAccess { http, tcp, ..empty };
        let missing: Vec<_> = ids
            .iter()
            .filter(|id| !access.http.contains(*id) && !access.tcp.contains(*id))
            .collect();
        if missing.is_empty() {
            return Ok(access);
        }
        // Existing services receive a recipient-only review. Resolving a
        // fresh share could replace the approved endpoint or its providers.
        let registered: BTreeSet<_> = exports
            .iter()
            .filter_map(|export| {
                http_service::HttpService::from_export(export)
                    .map(|service| service.id().clone())
                    .or_else(|| {
                        tcp_service::TcpService::from_export(export)
                            .map(|service| service.id().clone())
                    })
            })
            .collect();
        let mut providers = None;
        for id in missing {
            let unapproved = || CommandServices::missing_approval(id, home, consumer);
            if registered.contains(id) {
                let link = link.ok_or_else(unapproved)?;
                let plan = NamedServiceAccess::from_exports(&exports, id, home, consumer, now)
                    .map_err(io::Error::other)?
                    .ok_or_else(unapproved)?;
                let candidate = plan.apply(config.clone(), now).map_err(io::Error::other)?;
                if !self
                    .named_access_extension_ready(owner, link, &plan, &candidate, evidence)
                    .await
                    .map_err(|_| io::Error::other("Command service placement is unavailable."))?
                {
                    return Err(unapproved());
                }
                access.pending_http |= plan.protocol() != tcp_service::PROTOCOL;
                access.reviews.push(CommandServiceReview::Named(
                    NamedServiceReview::extend_access(&plan),
                ));
                continue;
            }
            if providers.is_none() {
                providers = Some(
                    available_web_providers(self, owner, "", evidence)
                        .await
                        .map_err(|_| io::Error::other("Command service offers are unavailable."))?,
                );
            }
            let providers = providers
                .as_deref()
                .expect("providers loaded for the new service");
            let request = NamedServiceRequest {
                service_id: http_service::address(id),
                endpoint: None,
                offer: None,
                offer_digest: None,
                paired_nodes: consumer != home,
            };
            let mut offers = request
                .selectable_offers(
                    providers.iter().map(|(_, manifest, _)| manifest),
                    now,
                    live_named_offer_filter(self, providers, now),
                )
                .map_err(|_| unapproved())?;
            let is_http = |offer: &tofu_resource_fabric::changes::NamedServiceOffer| {
                matches!(offer.intent, ChangeIntent::ShareHttpService { .. })
            };
            if matches!(transport, NamedTransport::HttpRead) {
                offers.retain(is_http);
            } else if offers.iter().any(|offer| !is_http(offer))
                && link.is_some_and(|link| {
                    !self.desktop_commands.workspace_command_services_available(
                        link,
                        EXEC_SERVICES_NAMED_HTTP_VERSION,
                    )
                })
            {
                offers.retain(|offer| !is_http(offer));
            }
            if offers.is_empty() {
                return Err(unapproved());
            }
            access.pending_http |= offers.iter().any(is_http);
            let review = if offers.len() == 1 {
                let offer = offers.pop().expect("one usable named service offer");
                NamedServiceReview::for_offer(id.clone(), consumer.clone(), offer.digest)
            } else {
                NamedServiceReview::for_choices(id.clone(), consumer.clone(), offers)
            };
            access.reviews.push(CommandServiceReview::Named(review));
        }
        Ok(access)
    }

    pub(super) async fn named_http_read_review(
        &self,
        owner: i64,
        id: &ServiceId,
        config: &Map<String, Value>,
    ) -> Option<NamedServiceReview> {
        let home = NodeId::parse("home").expect("stable Home identity");
        let access = self
            .named_access(
                owner,
                &home,
                &home,
                config,
                &[id.clone()].into(),
                None,
                None,
                NamedTransport::HttpRead,
            )
            .await
            .ok()?;
        match access.reviews.into_iter().next()? {
            CommandServiceReview::Named(review) => Some(review),
            CommandServiceReview::PublicWeb(_) => None,
        }
    }

    /// Use the ordinary placement authority on an in-memory candidate.
    /// A recipient-specific denial still applies after the grant is added.
    pub(super) async fn named_access_extension_ready(
        &self,
        owner: i64,
        link: &crate::routes::desktop_workspace::Link,
        plan: &NamedServiceAccess,
        candidate: &Map<String, Value>,
        evidence: Option<&EgressEvidence>,
    ) -> std::result::Result<bool, super::RouteStorageError> {
        let consumer = &plan.request.consumer;
        let id = plan.service_id();
        if plan.protocol() == tcp_service::PROTOCOL {
            let now = now_millis() as f64 / 1000.0;
            let inventory = self
                .live_tcp_inventory(
                    owner,
                    Some(link),
                    consumer,
                    candidate,
                    |current| current == id,
                    evidence,
                )
                .await?;
            return Ok(inventory.is_some_and(|(inventory, _)| {
                tcp_service::place_tcp_service(&inventory, consumer, id, now)
                    .is_some_and(|(provider, _, _)| plan.providers().contains(&provider))
            }));
        }
        let source = Some((consumer, link.credential.as_str()));
        Ok(self
            .select_http_service_in_config(
                owner,
                &link.tenant,
                source,
                id,
                true,
                &BTreeSet::new(),
                candidate,
                evidence,
            )
            .await?
            .is_some_and(|(provider, _, _)| plan.providers().contains(&provider)))
    }

    pub(super) async fn command_network_admission(
        &self,
        owner: i64,
        config: &Map<String, Value>,
        node: &NodeId,
        link: Option<&crate::routes::desktop_workspace::Link>,
        request: &tofu_resource_fabric::network::relay_socket::CommandNetworkRequest,
        inventory: Option<&Inventory>,
        check_tcp: bool,
        evidence: Option<&EgressEvidence>,
    ) -> io::Result<CommandNetworkAdmission> {
        use tofu_resource_fabric::native_workspace::EXEC_SERVICES_WEB_VERSION;
        use tofu_resource_fabric::network::public_page::PublicPage;
        let home = NodeId::parse("home").expect("stable Home identity");
        if let (Some(view), Some(link)) = (evidence, link) {
            if (!request.ids.is_empty() || !request.pages.is_empty())
                && !view.belongs_to(node, &link.credential)
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "The workspace pairing changed during placement.",
                ));
            }
        }
        let NamedAccess {
            http,
            tcp,
            pending_http,
            mut reviews,
        } = self
            .named_access(
                owner,
                &home,
                node,
                config,
                &request.ids,
                link,
                evidence,
                NamedTransport::Command,
            )
            .await?;
        let source = link.map(|link| (node, link.credential.as_str()));
        if let Some(link) = link.filter(|_| !request.ids.is_empty() || !request.pages.is_empty()) {
            let minimum = if !http.is_empty() || pending_http {
                EXEC_SERVICES_NAMED_HTTP_VERSION
            } else if !request.pages.is_empty() {
                EXEC_SERVICES_WEB_VERSION
            } else {
                1
            };
            if !self
                .desktop_commands
                .workspace_command_services_available(link, minimum)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    if minimum == EXEC_SERVICES_NAMED_HTTP_VERSION {
                        "Update the paired workspace node to use named HTTP services in commands."
                    } else if minimum == EXEC_SERVICES_WEB_VERSION {
                        "The paired workspace node needs the command web service feature."
                    } else {
                        "The paired workspace node needs the command TCP service feature."
                    },
                ));
            }
        }
        let pages = request
            .pages
            .iter()
            .map(|url| PublicPage::parse(url).ok_or(io::ErrorKind::InvalidInput))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let check_tcp_with_web = check_tcp || !reviews.is_empty();
        let named_tcp = if check_tcp_with_web {
            &tcp
        } else {
            &BTreeSet::new()
        };
        reviews.extend(
            self.command_service_reviews(
                owner, source, pages, &http, named_tcp, config, inventory, evidence,
            )
            .await?
            .into_iter()
            .map(CommandServiceReview::from),
        );
        if !check_tcp_with_web && !reviews.is_empty() && !tcp.is_empty() {
            self.check_tcp_service_placement(owner, link, node, config, &tcp, evidence)
                .await
                .map_err(io::Error::other)?;
        }
        Ok(CommandNetworkAdmission { http, reviews })
    }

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
        let move_requirements = request.workspace_move()?;
        let (config, _) = load_config(self, owner).await.map_err(|_| unavailable())?;
        let mut evidence = EgressEvidence::new(owner);
        let capture = request
            .has_shared_network_requirements(&config)
            .then_some(&mut evidence);
        if let Some(requirements) = move_requirements {
            let observed = capture_inventory(self, owner, &config, capture)
                .await
                .map_err(|_| unavailable())?
                .map_err(|detail| unavailable().with_reason(detail))?;
            return self
                .advise_workspace_move(owner, &config, observed, requirements, &evidence)
                .await;
        }
        let inventory = build_inventory_with_egress(self, owner, &config, capture)
            .await
            .map_err(|_| unavailable())?
            .map_err(|detail| unavailable().with_reason(detail))?;
        let now = now_millis() as f64 / 1000.0;
        let Some(alternatives) = request.take_workspace_alternatives(&inventory, now)? else {
            return self
                .advise_one_placement(owner, &inventory, &config, request, now, &evidence)
                .await;
        };

        let mut pending_review = None;
        let mut reasons = alternatives.unresolved;
        for address in alternatives.addresses {
            let candidate = request.for_workspace_candidate(address.clone());
            match self
                .advise_one_placement(owner, &inventory, &config, candidate, now, &evidence)
                .await
            {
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

    async fn advise_workspace_move(
        &self,
        owner: i64,
        config: &Map<String, Value>,
        observed: InventoryEvidence,
        requirements: WorkspaceMoveRequirements<'_>,
        evidence: &EgressEvidence,
    ) -> Result<Value> {
        let mut inventory = observed.clone().project(config).map_err(|reason| {
            FabricError::new(
                codes::NO_CANDIDATE,
                "The Home resource inventory is unavailable.",
            )
            .with_reason(reason)
        })?;
        let context = MoveEvaluation {
            owner,
            config,
            observed: &observed,
            requirements: &requirements,
            egress: evidence,
        };
        let candidates = match requirements.selection {
            WorkspaceMovePlacement::Selected(selection) => {
                let (intent, review) = selection.resolve(&inventory, observed.now)?;
                let (result, _) = self
                    .evaluate_workspace_move(&mut inventory, &intent, &review, &context)
                    .await?;
                return Ok(result);
            }
            WorkspaceMovePlacement::Search(search) => {
                search.candidates(&inventory, observed.now)?
            }
        };
        let mut reasons = candidates.unresolved;
        let mut awaiting_access = None;
        for (intent, review) in candidates.placements {
            let node = &review.selection.destination_node;
            match self
                .evaluate_workspace_move(&mut inventory, &intent, &review, &context)
                .await
            {
                Ok((result, MoveReadiness::Ready)) => return Ok(result),
                Ok((result, MoveReadiness::NetworkApproval)) => {
                    awaiting_access.get_or_insert(result);
                }
                Ok((_, MoveReadiness::Unavailable(issues))) => {
                    reasons.push(format!("{node}: {}", issues.join(". ")));
                }
                Err(error) => reasons.push(format!("{node}: {error}")),
            }
        }
        if let Some(result) = awaiting_access {
            return Ok(result);
        }
        Err(FabricError::new(
            codes::NO_CANDIDATE,
            "No different node has an unambiguous workspace destination with the requested toolchains and access.",
        ).with_reasons(reasons))
    }

    async fn evaluate_workspace_move(
        &self,
        inventory: &mut Inventory,
        intent: &ChangeIntent,
        review: &WorkspaceMoveReview,
        context: &MoveEvaluation<'_>,
    ) -> Result<(Value, MoveReadiness)> {
        let MoveEvaluation {
            owner,
            config,
            observed,
            requirements,
            egress,
        } = *context;
        let ChangeIntent::MoveWorkspace {
            workspace_id,
            alias,
            target_resource_id,
        } = intent
        else {
            return Err(FabricError::invalid(
                "workspace move evaluation requires a MoveWorkspace intent",
            ));
        };
        let mut staged_inventory;
        let staged_config;
        let (inventory, config) = if review.destination_offer().is_some() {
            staged_config = review
                .stage_destination(config.clone())
                .map_err(FabricError::invalid)?;
            staged_inventory = observed
                .clone()
                .project(&staged_config)
                .map_err(FabricError::invalid)?;
            (&mut staged_inventory, &staged_config)
        } else {
            (inventory, config)
        };
        let now = observed.now;
        let movement = WorkspaceMove::plan(
            inventory,
            workspace_id,
            alias.as_deref(),
            target_resource_id,
            true,
            now,
        )
        .map_err(|reason| FabricError::new(codes::NO_CANDIDATE, reason))?;
        if !review.matches(&movement) {
            return Err(FabricError::new(
                codes::NO_CANDIDATE,
                "The selected workspace roots changed during the check.",
            ));
        }
        let require_ready = match requirements.selection {
            WorkspaceMovePlacement::Search(_) => true,
            WorkspaceMovePlacement::Selected(selection) => selection.placement_digest.is_some(),
        };
        let runtimes = requirements
            .runtimes
            .unwrap_or(&review.requirements.runtimes);
        let services = requirements.effective_services(&review.requirements)?;
        let address = binding_uri(&movement.workspace, &movement.after);
        let mut result = review.view();
        let mut issues = Vec::new();
        let mut needs_network_review = false;
        if !runtimes.is_empty() {
            let runtime = if movement.target.node == inventory.home.node_id {
                tofu_resource_fabric::toolchain_discovery::check_home(
                    runtimes,
                    std::path::Path::new(&movement.target.root),
                    None,
                )
            } else {
                check_runtime_requirements(inventory, &movement.target.node, runtimes, now)
            };
            result["runtimes"] = match runtime {
                Ok(()) => json!({"state":"available","required":runtimes}),
                Err(message) if require_ready => {
                    return Err(FabricError::new(codes::NO_CANDIDATE, message))
                }
                Err(message) => {
                    issues.push(message.clone());
                    json!({"state":"unavailable","message":message,"required":runtimes})
                }
            };
        }
        movement
            .project_binding(&mut inventory.workspaces)
            .map_err(FabricError::invalid)?;
        match self
            .workspace_command_target(owner, inventory, &address, now, false)
            .await
        {
            Ok((target, approval)) => {
                // The stable address still points to the source outside this
                // projection. A standalone execution review would target it.
                result["execution"] = match approval {
                    Some(approval) => {
                        let message = approval.to_string();
                        if !review.selection.workspace_exec {
                            issues.push(message.clone());
                        }
                        json!({"state":"approval_required","message":message})
                    }
                    None => json!({"state":"authorized"}),
                };
                if !services.is_empty() && (!require_ready || issues.is_empty()) {
                    result["network"] = match self
                        .workspace_command_network(
                            owner,
                            inventory,
                            config,
                            &target,
                            &services,
                            true,
                            Some(egress),
                        )
                        .await
                    {
                        Ok(network) if network.reviews.is_empty() => json!({"state":"authorized"}),
                        Ok(network) => {
                            needs_network_review = true;
                            json!({"state":"approval_required","service_reviews":CommandServiceReviews::advice(&network.reviews)})
                        }
                        Err(error) => {
                            issues.push(error.to_string());
                            json!({"state":"unavailable","error":command_refusal(error)})
                        }
                    };
                }
            }
            Err(error) => {
                issues.push(error.to_string());
                result["execution"] = json!({"state":"unavailable","error":command_refusal(error)});
                if !services.is_empty() {
                    result["network"] = json!({"state":"unchecked","message":"The destination has no usable command transport."});
                }
            }
        }
        let readiness = if !issues.is_empty() {
            MoveReadiness::Unavailable(issues)
        } else if needs_network_review {
            MoveReadiness::NetworkApproval
        } else {
            MoveReadiness::Ready
        };
        if matches!(readiness, MoveReadiness::NetworkApproval) {
            result["recheck"] = requirements.recheck(review.pinned_selection());
        }
        if require_ready && matches!(readiness, MoveReadiness::NetworkApproval) {
            result["state"] = json!("network_approval_required");
        } else if (!require_ready || matches!(readiness, MoveReadiness::Ready))
            && (!review.selection.workspace_exec || result["execution"]["state"] != "unavailable")
        {
            result["review_request"] = review.review_request();
        }
        movement
            .reverse()
            .project_binding(&mut inventory.workspaces)
            .map_err(FabricError::invalid)?;
        Ok((
            json!({"evidence":"proposed_workspace_move","workspace_move":result}),
            readiness,
        ))
    }

    async fn advise_one_placement(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        request: AdviceRequest,
        now: f64,
        evidence: &EgressEvidence,
    ) -> Result<Value> {
        let mut advice = placement_advice::advise(inventory, request, now)?;
        if let Some(command) = advice.command {
            let (target, approval) = self
                .workspace_command_target(owner, inventory, &command.cwd, now, false)
                .await
                .map_err(command_refusal)?;
            if let WorkspaceCommandTarget::Local(path) = &target {
                self.open_home_workspace(inventory, path)
                    .await
                    .map_err(command_refusal)?;
            }
            let network = self
                .workspace_command_network(
                    owner,
                    inventory,
                    config,
                    &target,
                    &command.services,
                    true,
                    Some(evidence),
                )
                .await
                .map_err(command_refusal)?;
            let service_reviews = network.reviews;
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
                execution["service_reviews"] =
                    json!(CommandServiceReviews::advice(&service_reviews));
            }
        }
        if let Some(route) = advice.shared_route {
            let network = self
                .advise_shared_route(owner, inventory, config, route, evidence)
                .await?;
            if network["state"] == "approval_required" {
                if let Some(execution) = advice
                    .summary
                    .get_mut("execution")
                    .and_then(Value::as_object_mut)
                {
                    execution.remove("run_command");
                }
            }
            advice.summary["network"] = network;
        }
        Ok(advice.summary)
    }

    pub(super) async fn workspace_command_network(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        target: &WorkspaceCommandTarget,
        services: &CommandServices,
        check_tcp: bool,
        evidence: Option<&EgressEvidence>,
    ) -> io::Result<CommandNetworkAdmission> {
        let (node, link) = match target {
            WorkspaceCommandTarget::Local(path) => (&path.node_id, None),
            WorkspaceCommandTarget::Paired { path, link } => (&path.node_id, Some(link)),
        };
        let request =
            tofu_resource_fabric::network::relay_socket::CommandNetworkRequest::from_services(
                services,
            );
        self.command_network_admission(
            owner,
            config,
            node,
            link,
            &request,
            Some(inventory),
            check_tcp,
            evidence,
        )
        .await
    }

    async fn advise_shared_route(
        &self,
        owner: i64,
        inventory: &Inventory,
        config: &Map<String, Value>,
        route: SharedRouteAdvice,
        evidence: &EgressEvidence,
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
        let source = link
            .as_ref()
            .map(|link| (&consumer, link.credential.as_str()));
        if source.is_some_and(|(node, credential)| !evidence.belongs_to(node, credential)) {
            return Err(network_unavailable(
                "The workspace pairing changed during placement.",
            ));
        }
        let route_error = |error: io::Error| network_unavailable(error.to_string());
        let (address, provider, protocol) = match target {
            SharedRouteTarget::PublicPage(page) => {
                let Some(provider) = self
                    .command_web_provider_in_config(owner, source, &page, config, evidence)
                    .await
                    .map_err(|_| {
                        network_unavailable("The shared webpage inventory is unavailable.")
                    })?
                else {
                    let now = now_millis() as f64 / 1000.0;
                    let topology = NetworkTopology::build(inventory, now)?;
                    return public_route_requirement(
                        config,
                        &inventory.home.node_id,
                        &consumer,
                        &page,
                        &topology,
                        now,
                    )
                    .map(|review| review.advice());
                };
                (
                    page.target().to_owned(),
                    provider,
                    page.protocol().to_owned(),
                )
            }
            SharedRouteTarget::NamedService(id) => {
                let address = http_service::address(&id);
                let access = self
                    .named_access(
                        owner,
                        &inventory.home.node_id,
                        &consumer,
                        config,
                        &[id.clone()].into(),
                        link.as_ref(),
                        Some(evidence),
                        NamedTransport::Command,
                    )
                    .await
                    .map_err(command_refusal)?;
                if let Some(review) = access.reviews.first() {
                    return Ok(review.advice());
                }
                if access.http.contains(&id) {
                    let (provider, service) = self
                        .command_http_provider(owner, source, &id, config, evidence)
                        .await
                        .map_err(route_error)?;
                    (address, provider, service.protocol().to_owned())
                } else {
                    let current = self
                        .live_tcp_inventory(
                            owner,
                            link.as_ref(),
                            &consumer,
                            config,
                            |candidate| candidate == &id,
                            Some(evidence),
                        )
                        .await
                        .map_err(|_| {
                            network_unavailable("The TCP service inventory is unavailable.")
                        })?;
                    let now = now_millis() as f64 / 1000.0;
                    let (provider, _, _) = current
                        .as_ref()
                        .and_then(|(inventory, _)| {
                            tcp_service::place_tcp_service(inventory, &consumer, &id, now)
                        })
                        .ok_or_else(|| {
                            network_unavailable(format!(
                                "No currently eligible route from {consumer} to {address}."
                            ))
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
