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
    if !resource.health.is_usable() {
        return Err(format!(
            "resource {} is {}",
            resource.id,
            health_word(resource.health)
        ));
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

    let requires_writable_binding = matches!(
        request.operation,
        OperationKind::Write | OperationKind::Execute
    ) || required.iter().any(|cap| {
        matches!(
            cap.as_str(),
            crate::capability::WORKSPACE_WRITE
                | crate::capability::WORKSPACE_EXEC
                | crate::capability::WORKSPACE_TEST
        )
    });

    let mut binding_read_only_reason: Option<String> = None;
    let caps = match (&resource.kind, &request.path, &request.workspace_id) {
        (ResourceKind::Workspace, Some(path), Some(workspace_id)) => {
            let located = crate::workspace::locate(index.inventory(), workspace_id, path)
                .map_err(|error| format!("{} ({})", error.message, error.code))?;
            if requires_writable_binding && located.read_only {
                binding_read_only_reason =
                    Some(format!("workspace binding {} is read-only", located.alias));
            }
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
        _ => {
            if requires_writable_binding && resource.kind == ResourceKind::Workspace {
                let binding_read_only = workspace.is_some_and(|ws| {
                    ws.bindings.iter().any(|b| {
                        b.resource_id == resource.id
                            && b.mode == crate::workspace::WorkspaceMode::ReadOnly
                    })
                });
                if binding_read_only || resource.is_read_only() {
                    binding_read_only_reason =
                        Some(format!("workspace resource {} is read-only", resource.id));
                }
            }
            match precomputed_usable {
                Some(usable) => usable,
                None => index.usable_capabilities_on_node(node, resource, now),
            }
        }
    };
    let missing: Vec<String> = required
        .iter()
        .filter(|capability| !caps.contains(*capability))
        .map(Capability::to_string)
        .collect();
    if !missing.is_empty() {
        return Err(format!("missing capabilities: {}", missing.join(", ")));
    }
    if let Some(reason) = binding_read_only_reason {
        return Err(reason);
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
#[path = "placement_tests.rs"]
mod tests;
