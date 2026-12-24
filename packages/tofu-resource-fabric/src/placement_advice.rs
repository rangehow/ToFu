//! Ask the existing Resource Fabric planners for compact, read-only advice.
use crate::{
    capability::{WORKSPACE_EXEC, WORKSPACE_WRITE},
    command_services::CommandServices,
    error::{codes, FabricError, Result},
    joint_placement::{check_runtime_requirements, place_joint, JointPlacementRequest},
    migration::selection::{WorkspaceMoveSearch, WorkspaceMoveSelection},
    network::{
        http_service, place_network, public_page::PublicPage, service_exports::DataClassification,
        NetworkPlacementRequest,
    },
    placement::{PlacementDecision, PlacementRequest},
    policy::{OperationKind, PlacementPolicy},
    workspace::{
        locate, logical_workspace_uri, parse_workspace_uri, resolve_workspace_uri_for, LocatedPath,
        WorkspaceMode, WorkspaceRequirements, WorkspaceSelector,
    },
    workspace_execution::WorkspaceExecutionApproval,
    Inventory, NodeId, ResourceId, ServiceId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub fn schema() -> Value {
    let mut workspace_move = WorkspaceMoveSelection::schema(
        "Check a move and its execution prerequisites. Omit destination_node to find a different node that meets all required runtimes and services. The automatic search accepts workspace, alias and workspace_exec. When network access needs approval, use workspace_move.recheck to keep the same placement and requirements after approval. Use workspace_move.review_request when present to open the move review.",
    );
    workspace_move["required"] = json!(["workspace"]);
    json!({
        "type":"object",
        "description":"Plan where registered resources can be used. Returns logical addresses and approved command arguments without running anything.",
        "properties":{
            "workspace":{"type":"string","description":"Registered workspace name, ID, or tofu://workspace binding address."},
            "workspace_id":{"type":"string","description":"The registered workspace ID. Use this or workspace."},
            "workspace_candidates":WorkspaceCandidates::schema("With execute, find a runnable workspace. Omit workspace, workspace_id and path."),
            "workspace_move":workspace_move,

            "path":{"type":"string","description":"The workspace-relative logical path when a binding must be selected."},
            "execute":{"type":"boolean","description":"Check whether run_command can use the selected workspace on Home or a paired Linux node. If execution.review_request is returned, use it with resource_change to open the owner review."},
            "services":{"type":"object","additionalProperties":{"type":"string"},"description":"With execute or workspace_move, map environment names to tofu://service addresses or public HTTP(S) URLs. Omit to use saved workspace services, or pass an empty object to skip them for this check. Use each service review's review_request with resource_change. For offer_choices, ask which endpoint to review. For review_choices, ask whether to share the requested pages or the entire site with paired nodes."},
            "runtimes":{"type":"array","items":{"type":"string"},"description":"Toolchains such as cargo. Omit to use saved workspace toolchains, or pass an empty array to skip them for this check."},
            "model_resource_id":{"type":"string","description":"Optional registered model service resource."},
            "service_id":{"type":"string","description":"Optional registered dependency service."},
            "network":{
                "description":"Find an approved shared route by public HTTP(S) URL or tofu://service address. Add workspace to check its current node instead of Home. Use network.review_request with resource_change when present. For network.offer_choices, let the user choose an endpoint before using that option's review_request. Queries do not connect to the target.",
                "anyOf":[
                    {"type":"string"},
                    {"type":"object","description":"Look up an exact target from registered network observations.","properties":{
                        "target":{"type":"string"},"protocol":{"type":"string"}
                    },"required":["target","protocol"],"additionalProperties":false}
                ]
            }
        },
        "additionalProperties":false
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdviceRequest {
    workspace: Option<String>,
    workspace_id: Option<WorkspaceId>,
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_candidates: Option<WorkspaceCandidates>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_move: Option<WorkspaceMovePlacement>,
    #[serde(default)]
    execute: bool,
    services: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtimes: Option<BTreeSet<String>>,
    model_resource_id: Option<ResourceId>,
    service_id: Option<ServiceId>,
    network: Option<Network>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Network {
    Address(String),
    Observed { target: String, protocol: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum WorkspaceCandidates {
    Explicit(Vec<String>),
    Scope(WorkspaceCandidateScope),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceCandidateScope {
    Registered,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum WorkspaceMovePlacement {
    Selected(WorkspaceMoveSelection),
    Search(WorkspaceMoveSearch),
}

pub struct WorkspaceMoveRequirements<'a> {
    pub selection: &'a WorkspaceMovePlacement,
    pub runtimes: Option<&'a BTreeSet<String>>,
    pub services: Option<CommandServices>,
}

impl WorkspaceMoveRequirements<'_> {
    pub fn effective_services(&self, saved: &WorkspaceRequirements) -> Result<CommandServices> {
        match &self.services {
            Some(services) => Ok(services.clone()),
            None => saved.command_services(),
        }
    }

    pub fn recheck(&self, pinned_selection: Value) -> Value {
        let mut request = json!({"workspace_move": pinned_selection});
        if let Some(runtimes) = self.runtimes {
            request["runtimes"] = json!(runtimes);
        }
        if let Some(services) = &self.services {
            request["services"] = json!(services.addresses());
        }
        request
    }
}

pub struct WorkspaceAlternatives {
    pub addresses: Vec<String>,
    pub unresolved: Vec<String>,
    pub may_review: bool,
}

fn placement(
    operation: OperationKind,
    workspace_id: Option<WorkspaceId>,
    path: Option<String>,
    resource_id: Option<ResourceId>,
) -> PlacementRequest {
    PlacementRequest {
        operation,
        policy: PlacementPolicy::default(),
        workspace_id,
        path,
        resource_id,
        required_capabilities: Default::default(),
        preferred_nodes: Vec::new(),
        required_labels: Default::default(),
        signals: Default::default(),
    }
}

fn destination(decision: PlacementDecision) -> Value {
    json!({
        "node": decision.node_id,
        "resource": decision.resource_id,
        "transport": decision.access.kind,
    })
}

impl AdviceRequest {
    pub fn parse(input: &Value) -> Result<Self> {
        serde_json::from_value(input.clone())
            .map_err(|_| FabricError::invalid("Invalid resource placement requirements."))
    }

    pub fn parse_workspace_move_recheck(input: &Value) -> Result<Self> {
        let request = Self::parse(input)?;
        let invalid =
            || FabricError::invalid("Use the pinned recheck from the workspace move preflight.");
        let Some(WorkspaceMovePlacement::Selected(selection)) = request.workspace_move.as_ref()
        else {
            return Err(invalid());
        };
        if selection.placement_digest.as_ref().is_none_or(|digest| {
            digest.len() != 64
                || !digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) || selection
            .destination_directory
            .as_ref()
            .is_none_or(|id| crate::ids::validate_alias(id).is_err())
            || crate::ids::validate_alias(&selection.destination_node).is_err()
            || !parse_workspace_uri(&selection.workspace).is_ok_and(|(_, _, path)| path.is_empty())
            || selection.destination_path.is_some()
            || selection.alias.is_some()
        {
            return Err(invalid());
        }
        request.workspace_move()?;
        Ok(request)
    }

    pub fn has_shared_network_requirements(&self, config: &serde_json::Map<String, Value>) -> bool {
        matches!(self.network, Some(Network::Address(_)))
            || self
                .services
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|services| !services.is_empty())
            || (self.services.is_none()
                && (self.execute || self.workspace_move.is_some())
                && config
                    .get("workspaces")
                    .and_then(Value::as_array)
                    .is_some_and(|workspaces| {
                        workspaces.iter().any(|workspace| {
                            workspace["requirements"]["services"]
                                .as_object()
                                .is_some_and(|services| !services.is_empty())
                        })
                    }))
    }

    pub fn workspace_move(&self) -> Result<Option<WorkspaceMoveRequirements<'_>>> {
        let Some(selection) = &self.workspace_move else {
            return Ok(None);
        };
        if self.workspace.is_some()
            || self.workspace_id.is_some()
            || self.workspace_candidates.is_some()
            || self.path.is_some()
            || self.execute
            || self.model_resource_id.is_some()
            || self.service_id.is_some()
            || self.network.is_some()
        {
            return Err(FabricError::invalid(
                "Use workspace_move on its own or with services and runtimes.",
            ));
        }
        let services = self
            .services
            .as_ref()
            .map(|value| CommandServices::from_tool(Some(value)))
            .transpose()
            .map_err(|error| FabricError::invalid(error.to_string()))?;
        Ok(Some(WorkspaceMoveRequirements {
            selection,
            runtimes: self.runtimes.as_ref(),
            services,
        }))
    }

    pub fn take_workspace_alternatives(
        &mut self,
        inventory: &Inventory,
        now: f64,
    ) -> Result<Option<WorkspaceAlternatives>> {
        let Some(candidates) = self.workspace_candidates.take() else {
            return Ok(None);
        };
        if !self.execute
            || self.workspace.is_some()
            || self.workspace_id.is_some()
            || self.path.is_some()
        {
            return Err(FabricError::invalid(
                "Use workspace_candidates with execute in place of workspace, workspace_id, and path.",
            ));
        }
        candidates.resolve(inventory, now).map(Some)
    }

    pub fn for_workspace_candidate(&self, address: String) -> Self {
        let mut fixed = self.clone();
        fixed.workspace = Some(address);
        fixed
    }

    fn locate_workspace(&self, inventory: &Inventory) -> Result<Option<(LocatedPath, String)>> {
        if self.workspace.is_some() && self.workspace_id.is_some() {
            return Err(FabricError::invalid("Use workspace or workspace_id."));
        }
        if let Some(reference) = &self.workspace {
            let (id, alias, relative) = WorkspaceSelector::resolve_reference(
                reference,
                self.path.as_deref(),
                &inventory.workspaces,
            )?;
            let path = format!("{alias}/{relative}");
            return Ok(Some((locate(inventory, &id, &path)?, path)));
        }
        let Some(id) = &self.workspace_id else {
            return Ok(None);
        };
        let path = self.path.clone().unwrap_or_default();
        let path = if path.is_empty() {
            inventory
                .workspace(id)
                .and_then(|workspace| workspace.bindings.iter().find(|binding| binding.primary))
                .map_or(path, |binding| binding.alias.clone())
        } else {
            path
        };
        Ok(Some((locate(inventory, id, &path)?, path)))
    }
}

impl WorkspaceCandidates {
    pub fn schema(context: &str) -> Value {
        json!({
            "description":format!("{context} Use only when any of the alternatives can run the task. Supply registered workspace names, IDs or exact binding addresses in preference order, or use registered for any already-approved workspace."),
            "anyOf":[
                {"type":"array","minItems":1,"items":{"type":"string"}},
                {"type":"string","enum":["registered"]}
            ]
        })
    }

    pub fn allows_review(&self) -> bool {
        matches!(self, Self::Explicit(_))
    }

    pub fn resolve(self, inventory: &Inventory, now: f64) -> Result<WorkspaceAlternatives> {
        match self {
            Self::Explicit(references) => {
                if references.is_empty() {
                    return Err(FabricError::invalid(
                        "Provide at least one workspace candidate.",
                    ));
                }
                let mut seen = BTreeSet::new();
                let mut addresses = Vec::new();
                let mut unresolved = Vec::new();
                for reference in references {
                    let (id, alias, relative) = match WorkspaceSelector::resolve_reference(
                        &reference,
                        None,
                        &inventory.workspaces,
                    ) {
                        Ok(location) => location,
                        Err(error) => {
                            unresolved.push(format!("{reference:?}: {error}"));
                            continue;
                        }
                    };
                    let address = logical_workspace_uri(&id, &alias, &relative);
                    if seen.insert(address.clone()) {
                        addresses.push(address);
                    }
                }
                Ok(WorkspaceAlternatives {
                    addresses,
                    unresolved,
                    may_review: true,
                })
            }
            Self::Scope(WorkspaceCandidateScope::Registered) => {
                let mut candidates = Vec::new();
                for workspace in &inventory.workspaces {
                    for binding in &workspace.bindings {
                        if binding.mode != WorkspaceMode::ReadWrite {
                            continue;
                        }
                        let address = logical_workspace_uri(&workspace.id, &binding.alias, "");
                        if resolve_workspace_uri_for(inventory, &address, WORKSPACE_EXEC, now)
                            .is_ok()
                        {
                            candidates.push((
                                binding.node_id != inventory.home.node_id,
                                !binding.primary,
                                address,
                            ));
                        }
                    }
                }
                candidates.sort_unstable();
                let addresses = candidates
                    .into_iter()
                    .map(|(_, _, address)| address)
                    .collect();
                Ok(WorkspaceAlternatives {
                    addresses,
                    unresolved: Vec::new(),
                    may_review: false,
                })
            }
        }
    }
}

#[derive(Debug)]
pub struct CommandAdvice {
    pub cwd: String,
    pub services: CommandServices,
    pub runtimes: BTreeSet<String>,
}

impl CommandAdvice {
    pub fn arguments(&self) -> Value {
        // Pin even empty requirements. A direct command inherits omitted
        // categories, which may change between advice and execution.
        json!({"cwd": self.cwd, "services": self.services.addresses(), "runtimes": self.runtimes})
    }
}

#[derive(Debug)]
pub struct Advice {
    pub summary: Value,
    pub command: Option<CommandAdvice>,
    pub shared_route: Option<SharedRouteAdvice>,
}

#[derive(Debug)]
pub struct SharedRouteAdvice {
    pub consumer: NodeId,
    pub target: SharedRouteTarget,
}

#[derive(Debug)]
pub enum SharedRouteTarget {
    PublicPage(PublicPage),
    NamedService(ServiceId),
}

pub fn advise(inventory: &Inventory, request: AdviceRequest, now: f64) -> Result<Advice> {
    if request.workspace_candidates.is_some() || request.workspace_move.is_some() {
        return Err(FabricError::invalid(
            "Workspace alternatives and moves need live Home placement checks.",
        ));
    }
    if request.workspace.is_none()
        && request.workspace_id.is_none()
        && (request.execute || request.path.is_some())
    {
        return Err(FabricError::invalid("Select a registered workspace first."));
    }
    let explicit_services = request
        .services
        .as_ref()
        .map(|value| CommandServices::from_tool(Some(value)))
        .transpose()
        .map_err(|error| FabricError::invalid(error.to_string()))?;
    if !request.execute
        && (request
            .runtimes
            .as_ref()
            .is_some_and(|runtimes| !runtimes.is_empty())
            || explicit_services
                .as_ref()
                .is_some_and(|services| !services.is_empty()))
    {
        return Err(FabricError::invalid(
            "Runtime and command service requirements need an execution request.",
        ));
    }
    let location = request.locate_workspace(inventory)?;
    let saved = location
        .as_ref()
        .and_then(|(located, _)| inventory.workspace(&located.workspace_id))
        .map(|workspace| &workspace.requirements);
    let inherited = saved.filter(|_| request.execute);
    let runtimes = request
        .runtimes
        .or_else(|| inherited.map(|saved| saved.runtimes.clone()))
        .unwrap_or_default();
    let services = match (explicit_services, inherited) {
        (Some(services), _) => services,
        (None, Some(saved)) => saved.command_services()?,
        (None, None) => CommandServices::default(),
    };
    let mut joint_runtimes = runtimes.clone();
    if request.execute {
        if let Some((located, _)) = location
            .as_ref()
            .filter(|(located, _)| located.node == inventory.home.node_id)
        {
            crate::toolchain_discovery::check_home(
                &runtimes,
                std::path::Path::new(&located.absolute),
                None,
            )
            .map_err(|detail| FabricError::new(codes::NO_CANDIDATE, detail))?;
            joint_runtimes.clear();
        }
    }
    if location.is_none()
        && request.model_resource_id.is_none()
        && request.service_id.is_none()
        && request.network.is_none()
    {
        return Err(FabricError::invalid(
            "Choose a workspace, model, service, or observed network target.",
        ));
    }
    // An address follows its binding. Another node with a shared mount must
    // never be presented as the execution target for this address.
    let workspace = |operation| {
        location.as_ref().map(|(located, path)| {
            placement(
                operation,
                Some(located.workspace_id.clone()),
                Some(path.clone()),
                Some(located.resource.clone()),
            )
        })
    };
    let address = location.as_ref().map(|(located, _)| {
        logical_workspace_uri(&located.workspace_id, &located.alias, &located.relative)
    });
    let mut requested_placement = JointPlacementRequest {
        storage: workspace(OperationKind::Read),
        execution: request
            .execute
            .then(|| workspace(OperationKind::Execute))
            .flatten(),
        required_runtimes: joint_runtimes,
        min_accelerator_free_gib: None,
        model: request
            .model_resource_id
            .map(|id| placement(OperationKind::Infer, None, None, Some(id))),
        model_residency: None,
        network: None,
        service_id: request.service_id,
    };
    let plan = match place_joint(inventory, &requested_placement, now) {
        Ok(plan) => plan,
        Err(error) if request.execute => {
            // Keep the command requirements for the Home to check live. A
            // writable binding alone cannot authorize an execution review.
            let Some(writable) = address.as_ref().and_then(|uri| {
                resolve_workspace_uri_for(inventory, uri, WORKSPACE_WRITE, now).ok()
            }) else {
                return Err(error);
            };
            if WorkspaceExecutionApproval::missing_grant(inventory, &writable, now).is_none() {
                return Err(error);
            }
            check_runtime_requirements(
                inventory,
                &writable.node_id,
                &requested_placement.required_runtimes,
                now,
            )
            .map_err(|detail| FabricError::new(codes::NO_CANDIDATE, detail))?;
            requested_placement.execution = None;
            place_joint(inventory, &requested_placement, now)?
        }
        Err(error) => return Err(error),
    };

    let mut output = json!({"evidence": "authorized_resource_placement"});
    if let Some(requirements) = saved.filter(|saved| !request.execute && !saved.is_empty()) {
        output["workspace_requirements"] = json!(requirements);
    }
    let consumer = plan
        .execution
        .as_ref()
        .or(plan.storage.as_ref())
        .map_or(&inventory.home.node_id, |placement| &placement.node_id);
    let shared_route = match request.network {
        Some(Network::Observed { target, protocol }) => {
            let path = place_network(
                inventory,
                &NetworkPlacementRequest {
                    consumer_node_id: consumer.clone(),
                    target,
                    protocol,
                    data_classification: DataClassification::Restricted,
                    home_id: None,
                    task_id: None,
                    task_scope: None,
                    configured_proxy_available: false,
                    requires_source_egress: false,
                    preferred_provider_nodes: Vec::new(),
                    excluded_provider_nodes: Default::default(),
                },
                now,
            )?;
            output["network"] = json!({
                "mode": path.mode,
                "provider": path.provider_node_id,
                "target": path.target,
            });
            None
        }
        Some(Network::Address(address)) => {
            let target = http_service::parse_address(&address)
                .map(SharedRouteTarget::NamedService)
                .or_else(|| PublicPage::parse(&address).map(SharedRouteTarget::PublicPage))
                .ok_or_else(|| FabricError::invalid(
                    "Provide a tofu://service address or a public HTTP(S) URL without credentials, a query or fragment.",
                ))?;
            Some(SharedRouteAdvice {
                consumer: consumer.clone(),
                target,
            })
        }
        None => None,
    };
    if let Some(decision) = plan.storage {
        output["storage"] = destination(decision);
        output["storage"]["address"] = json!(address);
    }
    if let Some(decision) = plan.execution {
        output["execution"] = destination(decision);
    }
    if let Some(decision) = plan.model {
        output["model"] = destination(decision);
    }
    if let Some(service) = plan.service {
        output["service"] = json!({"id": service.service_id, "node": service.node_id});
    }
    let command = address
        .filter(|_| request.execute)
        .map(|cwd| CommandAdvice {
            cwd,
            services,
            runtimes,
        });
    Ok(Advice {
        summary: output,
        command,
        shared_route,
    })
}

#[cfg(test)]
#[path = "placement_advice_tests.rs"]
mod tests;
