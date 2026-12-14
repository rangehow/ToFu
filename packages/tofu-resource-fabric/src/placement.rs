//! Deterministic resource placement.
//!
//! The planner says what a step needs; this module decides where it can run.
//! Hard constraints come first (identity, workspace, grant, capability,
//! access, labels, health); scoring only orders the survivors. A write or an
//! environment-bound execution is never moved to another node by scoring.

use crate::access::{support, Health};
use crate::capability::Capability;
use crate::domain::{Inventory, InventoryIndex, Node, Resource, ResourceKind};
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId, WorkspaceId};
use crate::policy::{OperationKind, PlacementMode, PlacementPolicy};
use crate::workspace::{AccessRef, DistributedWorkspace};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Product weights from the design (section 8.2). They are policy, not a
/// tuning surface: changing them changes what the product prefers.
const WEIGHT_AFFINITY: f64 = 35.0;
const WEIGHT_CAPACITY: f64 = 30.0;
const WEIGHT_HEALTH: f64 = 25.0;
const WEIGHT_COST: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub struct PlacementSignals {
    /// Caller-supplied free-capacity ratio in `0..=1`. This crate never probes
    /// hardware; absent means neutral.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_ratio: Option<f64>,
    /// Relative cost in `0..=1` (0 is cheapest). Absent means neutral.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_ratio: Option<f64>,
}

impl PlacementSignals {
    fn validate(self) -> Result<Self> {
        for (label, value) in [
            ("free_ratio", self.free_ratio),
            ("cost_ratio", self.cost_ratio),
        ] {
            if let Some(value) = value {
                if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!("{label} must be within 0..=1"),
                    ));
                }
            }
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementRequest {
    #[serde(default)]
    pub policy: PlacementPolicy,
    pub operation: OperationKind,
    #[serde(default)]
    pub required_capabilities: BTreeSet<Capability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    /// Logical workspace path (`backend/src/main.py`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ResourceId>,
    #[serde(default)]
    pub preferred_nodes: Vec<NodeId>,
    #[serde(default)]
    pub required_labels: BTreeSet<String>,
    #[serde(default)]
    pub signals: BTreeMap<NodeId, PlacementSignals>,
}

impl PlacementRequest {
    pub fn required(&self) -> BTreeSet<Capability> {
        let mut required = self.required_capabilities.clone();
        if let Some(capability) = self.operation.required_capability() {
            required.insert(capability);
        }
        required
    }

    pub fn validate(&self) -> Result<()> {
        self.policy.validate()?;
        if self.operation.is_location_bound()
            && !matches!(
                self.policy.mode,
                PlacementMode::Pinned | PlacementMode::WorkspaceAffinity
            )
        {
            return Err(FabricError::new(
                codes::WRITE_REQUIRES_AFFINITY,
                format!(
                    "{:?} must use pinned or workspace_affinity placement",
                    self.operation
                ),
            ));
        }
        if self.operation.is_location_bound() && self.workspace_id.is_none() {
            return Err(FabricError::new(
                codes::INVALID,
                "a location-bound operation requires workspace_id",
            ));
        }
        for (node, signals) in &self.signals {
            if !node.as_str().is_empty() {
                signals.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementDecision {
    pub node_id: NodeId,
    pub resource_id: ResourceId,
    pub access: AccessRef,
    pub policy: PlacementMode,
    pub score: f64,
    pub signals: PlacementSignals,
    pub reasons: Vec<String>,
}

struct Candidate<'a> {
    node: &'a Node,
    resource: &'a Resource,
    access: AccessRef,
    score: f64,
    signals: PlacementSignals,
    reasons: Vec<String>,
}

/// Resolve a request to one authorized resource, or refuse with every reason.
pub fn place(
    inventory: &Inventory,
    request: &PlacementRequest,
    now: f64,
) -> Result<PlacementDecision> {
    place_where(inventory, request, now, |_| Ok(()))
}

/// Resolve a request using a pre-built [`InventoryIndex`] for O(R_match * G_res)
/// placement across repeated queries over large inventories.
pub fn place_indexed(
    index: &InventoryIndex<'_>,
    request: &PlacementRequest,
    now: f64,
) -> Result<PlacementDecision> {
    place_where_indexed(index, request, now, |_| Ok(()))
}

pub(crate) fn place_where(
    inventory: &Inventory,
    request: &PlacementRequest,
    now: f64,
    requires: impl Fn(&Node) -> std::result::Result<(), String>,
) -> Result<PlacementDecision> {
    let index = inventory.index();
    place_where_indexed(&index, request, now, requires)
}

fn place_where_indexed<'a>(
    index: &InventoryIndex<'a>,
    request: &PlacementRequest,
    now: f64,
    requires: impl Fn(&Node) -> std::result::Result<(), String>,
) -> Result<PlacementDecision> {
    request.validate()?;
    let mode = effective_mode(request);
    let required = request.required();
    let mut refusals: Vec<String> = Vec::new();
    let mut decisions: Vec<Candidate<'_>> = Vec::new();
    let workspace = match &request.workspace_id {
        Some(workspace_id) => Some(index.workspace(workspace_id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_WORKSPACE,
                format!("workspace {workspace_id} is not registered"),
            )
        })?),
        None => None,
    };
    let bound: Option<BTreeSet<&ResourceId>> = workspace.map(|ws| {
        ws.bindings
            .iter()
            .map(|binding| &binding.resource_id)
            .collect()
    });
    let evaluate_candidate = |node, resource, precomputed_usable: Option<BTreeSet<Capability>>| {
        requires(node)?;
        evaluate(
            index,
            workspace,
            request,
            node,
            resource,
            &required,
            precomputed_usable,
            now,
        )
    };

    match mode {
        PlacementMode::Pinned => {
            let node_id = request.policy.node_id.as_ref().ok_or_else(|| {
                FabricError::new(codes::INVALID, "pinned placement requires node_id")
            })?;
            let node = index.node(node_id).ok_or_else(|| {
                FabricError::new(
                    codes::UNKNOWN_NODE,
                    format!("node {node_id} is not registered"),
                )
            })?;
            let resources = narrow_resources(node, request, &bound, &mut refusals)?;
            for resource in resources {
                match evaluate_candidate(node, resource, None) {
                    Ok(candidate) => decisions.push(candidate),
                    Err(reason) => refusals.push(format!("{}: {reason}", resource.id)),
                }
            }
        }
        PlacementMode::WorkspaceAffinity => {
            let workspace_id = request.workspace_id.as_ref().ok_or_else(|| {
                FabricError::new(
                    codes::INVALID,
                    "workspace_affinity placement requires workspace_id",
                )
            })?;
            let candidates = affinity_candidates(index, request, workspace_id, now)?;
            if candidates.is_empty() {
                refusals.push(format!(
                    "workspace {workspace_id} has no resource for this request"
                ));
            }
            for (node, resource, affinity_reason) in candidates {
                match evaluate_candidate(node, resource, None) {
                    Ok(mut candidate) => {
                        candidate.reasons.push(affinity_reason);
                        decisions.push(candidate);
                    }
                    Err(reason) => refusals.push(format!("{}: {reason}", resource.id)),
                }
            }
        }
        PlacementMode::Preferred | PlacementMode::AnyEligible => {
            let preferred_capability = request.policy.capability.as_ref();
            let mut visit = |node: &'a Node, resource: &'a Resource| {
                if !kind_matches(request.operation, resource.kind) {
                    return;
                }
                if request
                    .resource_id
                    .as_ref()
                    .is_some_and(|id| id != &resource.id)
                {
                    return;
                }
                if bound
                    .as_ref()
                    .is_some_and(|ids| !ids.contains(&resource.id))
                {
                    return;
                }
                let precomputed_usable = if let Some(capability) = preferred_capability {
                    if !resource.declared.contains(capability)
                        || !resource.available.contains(capability)
                    {
                        return;
                    }
                    let usable = index.usable_capabilities_on_node(node, resource, now);
                    if !usable.contains(capability) {
                        return;
                    }
                    Some(usable)
                } else {
                    None
                };
                match evaluate_candidate(node, resource, precomputed_usable) {
                    Ok(candidate) => decisions.push(candidate),
                    Err(reason) => {
                        if request.policy.mode == PlacementMode::Preferred {
                            refusals.push(format!("{}: {reason}", resource.id));
                        }
                    }
                }
            };
            if let Some(rid) = &request.resource_id {
                if let Some((node, resource)) = index.resource(rid) {
                    visit(node, resource);
                }
            } else if let Some(ws) = workspace {
                for binding in &ws.bindings {
                    if let Some((node, resource)) = index.resource(&binding.resource_id) {
                        visit(node, resource);
                    }
                }
            } else {
                for kind in matching_kinds(request.operation) {
                    for (node, resource) in index.resources_of_kind(*kind) {
                        visit(node, resource);
                    }
                }
            }
        }
    }

    let Some(winner) = select(decisions, request, mode) else {
        return Err(FabricError::new(
            codes::NO_CANDIDATE,
            "no authorized resource can satisfy this request",
        )
        .with_reasons(refusals));
    };
    Ok(PlacementDecision {
        node_id: winner.node.id.clone(),
        resource_id: winner.resource.id.clone(),
        access: winner.access,
        policy: mode,
        score: winner.score,
        signals: winner.signals,
        reasons: winner.reasons,
    })
}

fn matching_kinds(operation: OperationKind) -> &'static [ResourceKind] {
    match operation {
        OperationKind::Read | OperationKind::Write | OperationKind::Execute => {
            &[ResourceKind::Workspace]
        }
        OperationKind::Infer | OperationKind::ServiceInvoke => {
            &[ResourceKind::ModelService, ResourceKind::Service]
        }
    }
}

fn narrow_resources<'a>(
    node: &'a Node,
    request: &PlacementRequest,
    bound: &Option<BTreeSet<&ResourceId>>,
    refusals: &mut Vec<String>,
) -> Result<Vec<&'a Resource>> {
    let mut out = Vec::new();
    for resource in &node.resources {
        if !kind_matches(request.operation, resource.kind) {
            continue;
        }
        if request
            .resource_id
            .as_ref()
            .is_some_and(|id| id != &resource.id)
        {
            continue;
        }
        if bound
            .as_ref()
            .is_some_and(|ids| !ids.contains(&resource.id))
        {
            continue;
        }
        out.push(resource);
    }
    if out.is_empty() {
        refusals.push(format!(
            "node {} has no resource for {:?}",
            node.id, request.operation
        ));
    }
    Ok(out)
}

fn affinity_candidates<'a>(
    index: &InventoryIndex<'a>,
    request: &PlacementRequest,
    workspace_id: &WorkspaceId,
    _now: f64,
) -> Result<Vec<(&'a Node, &'a Resource, String)>> {
    let workspace = index.workspace(workspace_id).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_WORKSPACE,
            format!("workspace {workspace_id} is not registered"),
        )
    })?;

    if let Some(path) = &request.path {
        let located = crate::workspace::locate(index.inventory(), workspace_id, path)?;
        let mut out = Vec::new();
        let (node, resource) = index.resource(&located.resource).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_RESOURCE,
                format!("resource {} disappeared", located.resource),
            )
        })?;
        out.push((
            node,
            resource,
            format!("workspace binding {}", located.alias),
        ));
        // Shared storage: another binding that names the same filesystem and
        // absolute path is the same authority, not a relocated copy.
        for binding in &workspace.bindings {
            if binding.resource_id == located.resource {
                continue;
            }
            let Some((other_node, other_resource)) = index.resource(&binding.resource_id) else {
                continue;
            };
            let Some(other_root) = other_resource.workspace_root() else {
                continue;
            };
            if other_root.filesystem_id == located.filesystem_id
                && crate::workspace::same_absolute(
                    &other_root.root.join(&located.relative)?,
                    &located.absolute,
                )
            {
                out.push((
                    other_node,
                    other_resource,
                    format!(
                        "shared filesystem {} already holds this path through {}",
                        located.filesystem_id, binding.alias
                    ),
                ));
            }
        }
        return Ok(out);
    }

    if let Some(resource_id) = &request.resource_id {
        let (node, resource) = index.resource(resource_id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_RESOURCE,
                format!("resource {resource_id} is not registered"),
            )
        })?;
        let binding = workspace
            .bindings
            .iter()
            .find(|binding| &binding.resource_id == resource_id);
        let reason = match binding {
            Some(binding) => format!("workspace binding {}", binding.alias),
            None => format!("workspace {workspace_id} does not bind this resource"),
        };
        if binding.is_none() {
            return Err(FabricError::new(
                codes::INVALID,
                format!("resource {resource_id} is not a binding of workspace {workspace_id}"),
            ));
        }
        return Ok(vec![(node, resource, reason)]);
    }

    if workspace.bindings.len() == 1 {
        let binding = &workspace.bindings[0];
        let (node, resource) = index.resource(&binding.resource_id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_RESOURCE,
                format!("resource {} is not registered", binding.resource_id),
            )
        })?;
        return Ok(vec![(
            node,
            resource,
            format!("workspace binding {}", binding.alias),
        )]);
    }

    Err(FabricError::new(
        codes::INVALID,
        format!(
            "workspace {workspace_id} has several bindings; provide a logical path or resource_id"
        ),
    ))
}

fn kind_matches(operation: OperationKind, kind: ResourceKind) -> bool {
    match operation {
        OperationKind::Read | OperationKind::Write | OperationKind::Execute => {
            kind == ResourceKind::Workspace
        }
        OperationKind::Infer => kind == ResourceKind::ModelService || kind == ResourceKind::Service,
        OperationKind::ServiceInvoke => {
            kind == ResourceKind::Service || kind == ResourceKind::ModelService
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate<'a>(
    index: &InventoryIndex<'a>,
    workspace: Option<&'a DistributedWorkspace>,
    request: &PlacementRequest,
    node: &'a Node,
    resource: &'a Resource,
    required: &BTreeSet<Capability>,
    precomputed_usable: Option<BTreeSet<Capability>>,
    now: f64,
) -> std::result::Result<Candidate<'a>, String> {
    if !node.is_reachable() {
        return Err("node has no usable access path".into());
    }
    let missing_labels: Vec<&str> = request
        .required_labels
        .iter()
        .filter(|label| !node.labels.contains(*label))
        .map(String::as_str)
        .collect();
    if !missing_labels.is_empty() {
        return Err(format!("missing labels: {}", missing_labels.join(", ")));
    }

    let caps = match (&resource.kind, &request.path, &request.workspace_id) {
        (ResourceKind::Workspace, Some(path), Some(workspace_id)) => {
            let located = crate::workspace::locate(index.inventory(), workspace_id, path)
                .map_err(|error| format!("{} ({})", error.message, error.code))?;
            let relative = if located.resource == resource.id {
                located.relative
            } else {
                // A shared mount is the same authority, not a relocated copy.
                let Some(root) = resource.workspace_root() else {
                    return Err("request path resolves to another resource".into());
                };
                let candidate_absolute = root
                    .root
                    .join(&located.relative)
                    .map_err(|error| error.message)?;
                if root.filesystem_id == located.filesystem_id
                    && crate::workspace::same_absolute(&candidate_absolute, &located.absolute)
                {
                    located.relative
                } else {
                    return Err("request path resolves to another resource".into());
                }
            };
            index
                .usable_capabilities_for_path_on_node(node, resource, &relative, now)
                .map_err(|error| error.message)?
        }
        _ => match precomputed_usable {
            Some(usable) => usable,
            None => index.usable_capabilities_on_node(node, resource, now),
        },
    };
    let missing: Vec<String> = required
        .iter()
        .filter(|capability| !caps.contains(*capability))
        .map(Capability::to_string)
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing capabilities: {}", missing.join(", ")));
    }

    // One transport must carry the whole step.
    let mut selected = None;
    for path in node.usable_access() {
        let carries_all = required
            .iter()
            .all(|capability| support(path.kind, capability).is_possible());
        if carries_all {
            selected = Some(path);
            break;
        }
    }
    let Some(access_path) = selected else {
        return Err("no single access path carries every required capability".into());
    };
    let access = AccessRef {
        id: access_path.id.clone(),
        kind: access_path.kind,
        caveat: required
            .iter()
            .filter_map(|capability| support(access_path.kind, capability).caveat())
            .next()
            .map(str::to_string),
    };

    let signals = request
        .signals
        .get(&node.id)
        .copied()
        .unwrap_or_default()
        .validate()
        .map_err(|error| error.message)?;
    let mut reasons = vec![format!("access {} ({})", access.id, access.kind.as_str())];
    let affinity = affinity_score(workspace, request, node, resource, &mut reasons);
    let capacity = signals.free_ratio.unwrap_or(0.5);
    let cost = signals.cost_ratio.unwrap_or(0.5);
    let health = worst_health(node, resource, access_path.health);
    let score = WEIGHT_AFFINITY * affinity
        + WEIGHT_CAPACITY * capacity
        + WEIGHT_HEALTH * health.weight()
        + WEIGHT_COST * (1.0 - cost);
    reasons.push(format!("capacity {capacity:.2}"));
    reasons.push(format!("health {}", health_word(health)));
    if let Some(cost) = signals.cost_ratio {
        reasons.push(format!("cost {cost:.2}"));
    }
    Ok(Candidate {
        node,
        resource,
        access,
        score: (score * 1000.0).round() / 1000.0,
        signals,
        reasons,
    })
}

fn worst_health(node: &Node, resource: &Resource, access: Health) -> Health {
    let node_health = node.health();
    for health in [node_health, resource.health, access] {
        if !health.is_usable() {
            return health;
        }
    }
    if [node_health, resource.health, access].contains(&Health::Degraded) {
        Health::Degraded
    } else {
        Health::Healthy
    }
}

fn health_word(health: Health) -> &'static str {
    match health {
        Health::Healthy => "healthy",
        Health::Degraded => "degraded",
        Health::Offline => "offline",
        Health::Unknown => "unknown",
    }
}

fn affinity_score(
    workspace: Option<&DistributedWorkspace>,
    request: &PlacementRequest,
    node: &Node,
    resource: &Resource,
    reasons: &mut Vec<String>,
) -> f64 {
    if let Some(workspace) = workspace {
        if workspace
            .bindings
            .iter()
            .any(|binding| binding.resource_id == resource.id)
        {
            return 1.0;
        }
        if workspace
            .bindings
            .iter()
            .any(|binding| binding.node_id == node.id)
        {
            reasons.push("node hosts another binding of the workspace".into());
            return 0.6;
        }
    }
    if request
        .preferred_nodes
        .iter()
        .any(|preferred| preferred == &node.id)
    {
        reasons.push("preferred node".into());
        return 0.8;
    }
    if request.workspace_id.is_some() {
        0.2
    } else {
        0.3
    }
}

fn select<'a>(
    mut decisions: Vec<Candidate<'a>>,
    request: &PlacementRequest,
    policy: PlacementMode,
) -> Option<Candidate<'a>> {
    if decisions.is_empty() {
        return None;
    }
    let preferred_rank: BTreeMap<&NodeId, usize> = request
        .preferred_nodes
        .iter()
        .enumerate()
        .rev()
        .map(|(idx, node)| (node, idx))
        .collect();
    decisions.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let left_preferred = preferred_rank.get(&left.node.id).copied();
                let right_preferred = preferred_rank.get(&right.node.id).copied();
                left_preferred
                    .unwrap_or(usize::MAX)
                    .cmp(&right_preferred.unwrap_or(usize::MAX))
            })
            .then_with(|| left.node.id.cmp(&right.node.id))
            .then_with(|| left.resource.id.cmp(&right.resource.id))
    });
    let mut winner = decisions.remove(0);
    winner
        .reasons
        .insert(0, format!("policy {}", policy_word(policy)));
    Some(winner)
}

fn effective_mode(request: &PlacementRequest) -> PlacementMode {
    if request.policy.mode == PlacementMode::WorkspaceAffinity
        && request.workspace_id.is_none()
        && !request.operation.is_location_bound()
    {
        PlacementMode::AnyEligible
    } else {
        request.policy.mode
    }
}

fn policy_word(mode: PlacementMode) -> &'static str {
    match mode {
        PlacementMode::Pinned => "pinned",
        PlacementMode::WorkspaceAffinity => "workspace_affinity",
        PlacementMode::Preferred => "preferred",
        PlacementMode::AnyEligible => "any_eligible",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::{capability, WORKSPACE_READ};
    use crate::test_support::{fixture_inventory, now};

    fn workspace_id() -> WorkspaceId {
        WorkspaceId::parse("myproject").unwrap()
    }

    fn read_backend() -> PlacementRequest {
        PlacementRequest {
            policy: PlacementPolicy::default(),
            operation: OperationKind::Read,
            required_capabilities: BTreeSet::new(),
            workspace_id: Some(workspace_id()),
            path: Some("backend/src/main.py".into()),
            resource_id: None,
            preferred_nodes: Vec::new(),
            required_labels: BTreeSet::new(),
            signals: BTreeMap::new(),
        }
    }

    #[test]
    fn workspace_affinity_places_a_read_at_the_binding() {
        let inventory = fixture_inventory();
        let decision = place(&inventory, &read_backend(), now()).unwrap();
        assert_eq!(decision.node_id.as_str(), "backend-server");
        assert_eq!(decision.access.kind, crate::access::AccessKind::Ssh);
    }

    #[test]
    fn write_is_refused_under_any_eligible() {
        let inventory = fixture_inventory();
        let mut request = read_backend();
        request.operation = OperationKind::Write;
        request.policy.mode = PlacementMode::AnyEligible;
        let error = place(&inventory, &request, now()).unwrap_err();
        assert_eq!(error.code, codes::WRITE_REQUIRES_AFFINITY);
    }

    #[test]
    fn an_offline_binding_node_is_not_replaced_by_another_node() {
        let mut inventory = fixture_inventory();
        let node = inventory
            .nodes
            .iter_mut()
            .find(|node| node.id.as_str() == "backend-server")
            .unwrap();
        for access in &mut node.access {
            access.health = Health::Offline;
        }
        let mut request = read_backend();
        request.operation = OperationKind::Write;
        let error = place(&inventory, &request, now()).unwrap_err();
        assert_eq!(error.code, codes::NO_CANDIDATE);
        assert!(error
            .reasons
            .iter()
            .any(|reason| reason.contains("no usable access path")));
    }

    #[test]
    fn shared_storage_allows_the_same_files_through_another_node() {
        let mut inventory = fixture_inventory();
        let node = inventory
            .nodes
            .iter_mut()
            .find(|node| node.id.as_str() == "backend-server")
            .unwrap();
        for access in &mut node.access {
            access.health = Health::Offline;
        }
        // The fixture's "shared" binding already names the same filesystem id
        // and root as the backend binding: one mount, not a copy.
        let mut request = read_backend();
        request.path = Some("backend/shared.py".into());
        let decision = place(&inventory, &request, now()).unwrap();
        assert_eq!(decision.node_id.as_str(), "shared-server");
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("shared filesystem")));
    }

    #[test]
    fn inference_uses_a_model_service_and_does_not_need_a_workspace() {
        let inventory = fixture_inventory();
        let request = PlacementRequest {
            policy: PlacementPolicy::default(),
            operation: OperationKind::Infer,
            required_capabilities: BTreeSet::new(),
            workspace_id: None,
            path: None,
            resource_id: None,
            preferred_nodes: Vec::new(),
            required_labels: BTreeSet::new(),
            signals: BTreeMap::new(),
        };
        let decision = place(&inventory, &request, now()).unwrap();
        assert_eq!(decision.node_id.as_str(), "model-server");
        assert_eq!(decision.resource_id.as_str(), "local-llm");
    }

    #[test]
    fn a_model_outage_does_not_remove_file_placement() {
        let mut inventory = fixture_inventory();
        let index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "model-server")
            .unwrap();
        for access in &mut inventory.nodes[index].access {
            access.health = Health::Offline;
        }
        let request = PlacementRequest {
            policy: PlacementPolicy::default(),
            operation: OperationKind::Infer,
            required_capabilities: BTreeSet::new(),
            workspace_id: None,
            path: None,
            resource_id: None,
            preferred_nodes: Vec::new(),
            required_labels: BTreeSet::new(),
            signals: BTreeMap::new(),
        };
        assert!(place(&inventory, &request, now()).is_err());
        let read = place(&inventory, &read_backend(), now()).unwrap();
        assert_eq!(read.node_id.as_str(), "backend-server");
    }

    #[test]
    fn revoked_grants_close_every_access_path() {
        let mut inventory = fixture_inventory();
        // Give the backend node a healthy native path as well as SSH: neither
        // may bypass the owner's revocation.
        let index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "backend-server")
            .unwrap();
        inventory.nodes[index]
            .access
            .push(crate::access::AccessPath {
                id: crate::ids::AccessId::parse("backend-native").unwrap(),
                kind: crate::access::AccessKind::Native,
                enabled: true,
                authorized: true,
                health: Health::Healthy,
                ssh: None,
                service: None,
            });
        // Keep the unrelated shared mount out of this case: it is a different
        // resource with its own grant, not a second path to the revoked one.
        let shared_index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "shared-server")
            .unwrap();
        inventory.nodes[shared_index].resources[0]
            .workspace
            .as_mut()
            .unwrap()
            .filesystem_id = "fs-other".into();
        for grant in &mut inventory.grants {
            if grant.resource_id.as_str() == "backend" {
                grant.revoked = true;
            }
        }
        let error = place(&inventory, &read_backend(), now()).unwrap_err();
        assert_eq!(error.code, codes::NO_CANDIDATE);
        assert!(error
            .reasons
            .iter()
            .any(|reason| reason.contains("missing capabilities: workspace.read")));
    }

    #[test]
    fn scoring_is_deterministic_and_prefers_the_healthy_free_node() {
        let inventory = fixture_inventory();
        let mut request = PlacementRequest {
            policy: PlacementPolicy {
                mode: PlacementMode::AnyEligible,
                node_id: None,
                capability: None,
            },
            operation: OperationKind::Read,
            required_capabilities: BTreeSet::from([capability("workspace.read")]),
            workspace_id: None,
            path: None,
            resource_id: None,
            preferred_nodes: Vec::new(),
            required_labels: BTreeSet::new(),
            signals: BTreeMap::new(),
        };
        request.signals.insert(
            NodeId::parse("frontend-server").unwrap(),
            PlacementSignals {
                free_ratio: Some(0.95),
                cost_ratio: Some(0.1),
            },
        );
        let first = place(&inventory, &request, now()).unwrap();
        let second = place(&inventory, &request, now()).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.node_id.as_str(), "frontend-server");
        let other = place_where(&inventory, &request, now(), |node| {
            if node.id == first.node_id {
                Err("missing required runtime".into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_ne!(other.node_id, first.node_id);
    }

    #[test]
    fn a_pinned_node_is_never_widened() {
        let inventory = fixture_inventory();
        let mut request = read_backend();
        request.policy = PlacementPolicy {
            mode: PlacementMode::Pinned,
            node_id: Some(NodeId::parse("frontend-server").unwrap()),
            capability: None,
        };
        let error = place(&inventory, &request, now()).unwrap_err();
        assert_eq!(error.code, codes::NO_CANDIDATE);
    }

    #[test]
    fn a_pinned_resource_must_belong_to_the_requested_workspace() {
        let mut inventory = fixture_inventory();
        for grant in &mut inventory.grants {
            if grant.resource_id.as_str() == "frontend" {
                grant.revoked = true;
            }
        }
        let frontend_index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "frontend-server")
            .unwrap();
        inventory.nodes[frontend_index]
            .resources
            .push(crate::domain::Resource {
                id: ResourceId::parse("frontend-extra").unwrap(),
                node_id: NodeId::parse("frontend-server").unwrap(),
                kind: crate::domain::ResourceKind::Workspace,
                name: "frontend-extra".into(),
                declared: BTreeSet::from([capability(WORKSPACE_READ)]),
                available: BTreeSet::from([capability(WORKSPACE_READ)]),
                health: Health::Healthy,
                workspace: Some(crate::domain::WorkspaceRoot {
                    root: crate::path::RootPath::parse("/srv/frontend-extra").unwrap(),
                    filesystem_id: "fs-frontend-extra".into(),
                    read_only: false,
                }),
                model_service: None,
                compute: None,
                service: None,
                browser: None,
            });
        inventory.grants.push(crate::domain::Grant {
            id: crate::ids::GrantId::parse("grant-frontend-extra").unwrap(),
            node_id: NodeId::parse("frontend-server").unwrap(),
            resource_id: ResourceId::parse("frontend-extra").unwrap(),
            capabilities: BTreeSet::from([capability(WORKSPACE_READ)]),
            path_prefix: String::new(),
            expires_at: None,
            revoked: false,
        });
        let mut request = read_backend();
        request.path = None;
        request.resource_id = None;
        request.policy = PlacementPolicy {
            mode: PlacementMode::Pinned,
            node_id: Some(NodeId::parse("frontend-server").unwrap()),
            capability: None,
        };
        // The workspace's own frontend grant is revoked. A pinned node may not
        // substitute an unrelated resource just because it is reachable.
        let error = place(&inventory, &request, now()).unwrap_err();
        assert_eq!(error.code, codes::NO_CANDIDATE);
    }

    #[test]
    fn missing_labels_refuse_the_candidate() {
        let inventory = fixture_inventory();
        let mut request = read_backend();
        request.required_labels = BTreeSet::from(["windows".to_string()]);
        let error = place(&inventory, &request, now()).unwrap_err();
        assert_eq!(error.code, codes::NO_CANDIDATE);
        assert!(error
            .reasons
            .iter()
            .any(|reason| reason.contains("missing labels: windows")));
    }

    #[test]
    fn large_inventory_1000_nodes_5000_resources_10000_grants_parity_and_speed() {
        use crate::access::{AccessKind, AccessPath};
        use crate::domain::{Grant, HomeRecord, NodePolicy, NodeRole, WorkspaceRoot};
        use crate::ids::{AccessId, GrantId};
        use crate::path::RootPath;

        let read_cap = capability(WORKSPACE_READ);
        let mut nodes = Vec::with_capacity(1_000);
        let mut grants = Vec::with_capacity(10_000);
        let mut grant_seq = 0usize;

        for n in 0..1_000usize {
            let node_id = NodeId::parse(format!("node-{n:04}")).unwrap();
            let mut resources = Vec::with_capacity(5);
            for r in 0..5usize {
                let res_id = ResourceId::parse(format!("res-{n:04}-{r}")).unwrap();
                resources.push(Resource {
                    id: res_id.clone(),
                    node_id: node_id.clone(),
                    kind: ResourceKind::Workspace,
                    name: format!("ws-{n}-{r}"),
                    declared: BTreeSet::from([read_cap.clone()]),
                    available: BTreeSet::from([read_cap.clone()]),
                    health: Health::Healthy,
                    workspace: Some(WorkspaceRoot {
                        root: RootPath::parse(format!("/srv/n{n}/r{r}")).unwrap(),
                        filesystem_id: format!("fs-{n}-{r}"),
                        read_only: false,
                    }),
                    model_service: None,
                    compute: None,
                    service: None,
                    browser: None,
                });
                // Two grants per resource = 10,000 grants total.
                for g in 0..2usize {
                    grant_seq += 1;
                    grants.push(Grant {
                        id: GrantId::parse(format!("grant-{grant_seq:05}")).unwrap(),
                        node_id: node_id.clone(),
                        resource_id: res_id.clone(),
                        capabilities: BTreeSet::from([read_cap.clone()]),
                        path_prefix: if g == 1 { "sub".into() } else { String::new() },
                        expires_at: None,
                        revoked: false,
                    });
                }
            }
            let mut roles = BTreeSet::from([NodeRole::Execution]);
            let access_kind = if n == 0 {
                roles.insert(NodeRole::Home);
                AccessKind::Local
            } else {
                AccessKind::Ssh
            };
            nodes.push(Node {
                id: node_id,
                name: format!("Node {n}"),
                labels: if n == 777 {
                    BTreeSet::from(["gpu-rack".to_owned()])
                } else {
                    BTreeSet::new()
                },
                roles,
                access: vec![AccessPath {
                    id: AccessId::parse(format!("acc-{n:04}")).unwrap(),
                    kind: access_kind,
                    enabled: true,
                    authorized: true,
                    health: Health::Healthy,
                    ssh: None,
                    service: None,
                }],
                resources,
                policy: NodePolicy::default(),
            });
        }

        let inventory = Inventory {
            home: HomeRecord {
                node_id: NodeId::parse("node-0000").unwrap(),
                name: "Home".into(),
            },
            nodes,
            grants,
            workspaces: Vec::new(),
            services: Vec::new(),
            manifests: Vec::new(),
            network_observations: Vec::new(),
            network_exports: Vec::new(),
            task_network_grants: Vec::new(),
        };

        let mut request = PlacementRequest {
            policy: PlacementPolicy {
                mode: PlacementMode::AnyEligible,
                node_id: None,
                capability: Some(read_cap.clone()),
            },
            operation: OperationKind::Read,
            required_capabilities: BTreeSet::from([read_cap]),
            workspace_id: None,
            path: None,
            resource_id: None,
            preferred_nodes: vec![NodeId::parse("node-0777").unwrap()],
            required_labels: BTreeSet::from(["gpu-rack".to_owned()]),
            signals: BTreeMap::new(),
        };
        request.signals.insert(
            NodeId::parse("node-0777").unwrap(),
            PlacementSignals {
                free_ratio: Some(0.99),
                cost_ratio: Some(0.05),
            },
        );

        let started = std::time::Instant::now();
        let decision = place(&inventory, &request, now()).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(decision.node_id.as_str(), "node-0777");
        assert_eq!(decision.resource_id.as_str(), "res-0777-0");

        // Verify parity between `Inventory::usable_capabilities` and `InventoryIndex::usable_capabilities`.
        let index = inventory.index();
        let (node777, res777) = index
            .resource(&ResourceId::parse("res-0777-0").unwrap())
            .unwrap();
        assert_eq!(
            inventory.usable_capabilities(res777, now()),
            index.usable_capabilities(res777, now())
        );
        assert_eq!(
            index.usable_capabilities(res777, now()),
            index.usable_capabilities_on_node(node777, res777, now())
        );
        assert_eq!(place_indexed(&index, &request, now()).unwrap(), decision);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "indexed placement on 1k nodes / 5k resources / 10k grants took {elapsed:?}"
        );
    }
}
