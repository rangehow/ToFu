//! Network placement: selecting an authorized network path for a target.
//!
//! Selection priority (Resource Fabric 2.0 §7.1):
//! 1. Authorized direct reachability on the consumer node
//! 2. Configured proxy (when available and policy-permitted)
//! 3. Authorized single-hop Service Relay / Task-scoped Egress provider
//! 4. Registered Network Gateway
//! 5. Explicit typed refusal (never silently bypasses policy/auth/data denials)

use crate::domain::Inventory;
use crate::error::{codes, FabricError, Result};
use crate::ids::{GrantId, NodeId};
use crate::network::reachability::ReachabilityState;
use crate::network::service_exports::{
    evaluate_export_permission, BridgeKind, DataClassification, NetworkServiceExport,
};
use crate::network::topology::NetworkTopology;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPlacementMode {
    Direct,
    ConfiguredProxy,
    ServiceRelay,
    TaskScopedEgress,
    NetworkGateway,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPlacementRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_scope: Option<String>,
    pub consumer_node_id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_id: Option<NodeId>,
    pub target: String,
    pub protocol: String,
    #[serde(default)]
    pub configured_proxy_available: bool,
    pub data_classification: DataClassification,
    pub requires_source_egress: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preferred_provider_nodes: Vec<NodeId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub excluded_provider_nodes: BTreeSet<NodeId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPlacementDecision {
    pub mode: NetworkPlacementMode,
    pub provider_node_id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<GrantId>,
    pub target: String,
    pub reachability_state: ReachabilityState,
    pub hops: u8,
    pub reasons: Vec<String>,
}

/// Place a network access request onto an authorized, reachable path.
pub fn place_network(
    inventory: &Inventory,
    request: &NetworkPlacementRequest,
    now: f64,
) -> Result<NetworkPlacementDecision> {
    place_network_with_exports(
        inventory,
        request,
        now,
        PlacementPaths::Ordinary,
        |_| false,
        |export| export.target == request.target,
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum PlacementPaths {
    Ordinary,
    ApprovedRelay,
}

pub(super) fn place_network_with_exports(
    inventory: &Inventory,
    request: &NetworkPlacementRequest,
    now: f64,
    paths: PlacementPaths,
    may_attempt_without_evidence: impl Fn(&NetworkServiceExport) -> bool,
    allow_export: impl Fn(&NetworkServiceExport) -> bool,
) -> Result<NetworkPlacementDecision> {
    let topology = NetworkTopology::build(inventory, now)?;
    place_network_in_topology(
        inventory,
        &topology,
        request,
        now,
        paths,
        may_attempt_without_evidence,
        inventory.network_exports.iter()
            .filter(|export| export.protocol == request.protocol && allow_export(export)),
    )
}

pub(super) fn place_network_in_topology<'a>(
    inventory: &Inventory,
    topology: &NetworkTopology,
    request: &NetworkPlacementRequest,
    now: f64,
    paths: PlacementPaths,
    may_attempt_without_evidence: impl Fn(&NetworkServiceExport) -> bool,
    exports: impl Iterator<Item = &'a NetworkServiceExport>,
) -> Result<NetworkPlacementDecision> {
    if request.target.is_empty() || request.protocol.is_empty() {
        return Err(FabricError::new(
            codes::INVALID,
            "network placement requires non-empty target and protocol",
        ));
    }
    let home_id = request.home_id.as_ref().unwrap_or(&inventory.home.node_id);
    if inventory.node(&request.consumer_node_id).is_none() {
        return Err(FabricError::new(
            codes::UNKNOWN_NODE,
            format!(
                "consumer node {} is not registered",
                request.consumer_node_id
            ),
        ));
    }
    let mut reasons = Vec::new();
    let mut data_residency_blocked = false;
    let mut policy_blocked = false;
    let mut auth_blocked = false;

    // 1. Direct path on the consumer node.
    let direct_state = topology.state(&request.consumer_node_id, &request.target, now);
    if direct_state.is_non_bypassable_denial() {
        // Policy or authentication denial is NEVER bypassed by switching to another node!
        let code = if direct_state == ReachabilityState::PolicyDenied {
            codes::POLICY_DENIED
        } else {
            codes::AUTH_REQUIRED
        };
        return Err(FabricError::new(
            code,
            format!(
                "direct access from {} to {} is {} and cannot be bypassed via another node",
                request.consumer_node_id,
                request.target,
                direct_state.as_str()
            ),
        )
        .with_reason(format!(
            "direct:{}:{}",
            request.consumer_node_id,
            direct_state.as_str()
        )));
    }
    if paths == PlacementPaths::Ordinary
        && direct_state.is_usable()
        && !request
            .excluded_provider_nodes
            .contains(&request.consumer_node_id)
    {
        return Ok(NetworkPlacementDecision {
            mode: NetworkPlacementMode::Direct,
            provider_node_id: request.consumer_node_id.clone(),
            export_id: None,
            grant_id: None,
            target: request.target.clone(),
            reachability_state: direct_state,
            hops: 0,
            reasons: vec![format!(
                "direct path from {} is {}",
                request.consumer_node_id,
                direct_state.as_str()
            )],
        });
    }
    reasons.push(format!(
        "direct from {} is {}",
        request.consumer_node_id,
        direct_state.as_str()
    ));

    // 2. Configured proxy on the consumer/Home when available.
    if paths == PlacementPaths::Ordinary
        && request.configured_proxy_available
        && topology.is_node_online(&request.consumer_node_id)
        && !request
            .excluded_provider_nodes
            .contains(&request.consumer_node_id)
    {
        return Ok(NetworkPlacementDecision {
            mode: NetworkPlacementMode::ConfiguredProxy,
            provider_node_id: request.consumer_node_id.clone(),
            export_id: None,
            grant_id: None,
            target: request.target.clone(),
            reachability_state: ReachabilityState::Reachable,
            hops: 0,
            reasons: vec!["selected configured proxy on consumer node".into()],
        });
    }

    // 3 & 4. Authorized single-hop Service Relay / Task-scoped Egress / Network Gateway.
    let mut candidates: Vec<(u8, u8, usize, f64, NetworkPlacementDecision)> = Vec::new();
    for export in exports {
        if export.protocol != request.protocol {
            continue;
        }
        if paths == PlacementPaths::Ordinary && export.provider_node_id == request.consumer_node_id
        {
            continue;
        }
        if request
            .excluded_provider_nodes
            .contains(&export.provider_node_id)
        {
            reasons.push(format!(
                "export {} provider {} excluded",
                export.id, export.provider_node_id
            ));
            continue;
        }
        if !export
            .data_policy
            .permits(request.data_classification, request.requires_source_egress)
        {
            data_residency_blocked = true;
            reasons.push(format!(
                "export {} data policy denies {:?} (requires_source_egress={})",
                export.id, request.data_classification, request.requires_source_egress
            ));
            continue;
        }
        let (perm, grant_id) = evaluate_export_permission(
            export,
            home_id,
            &request.consumer_node_id,
            request.task_id.as_deref(),
            request.task_scope.as_deref(),
            &inventory.task_network_grants,
            now,
        );
        if !perm.effective {
            policy_blocked = true;
            reasons.push(format!("export {}: {}", export.id, perm.reasons.join(", ")));
            continue;
        }
        // Check provider node online and its reachability to target.
        let mut provider_state = topology.state(&export.provider_node_id, &export.target, now);
        // A broader export cannot bypass a denial specific to the requested page.
        if export.target != request.target {
            let requested_state = topology.state(&export.provider_node_id, &request.target, now);
            if requested_state.is_non_bypassable_denial() {
                provider_state = requested_state;
            }
        }
        if provider_state == ReachabilityState::PolicyDenied {
            policy_blocked = true;
            reasons.push(format!(
                "export {} provider {} has policy_denied for {}",
                export.id, export.provider_node_id, request.target
            ));
            continue;
        }
        if provider_state == ReachabilityState::AuthRequired {
            auth_blocked = true;
            reasons.push(format!(
                "export {} provider {} requires auth for {}",
                export.id, export.provider_node_id, request.target
            ));
            continue;
        }
        let try_live_route = topology.is_node_online(&export.provider_node_id)
            && matches!(
                provider_state,
                ReachabilityState::Unknown | ReachabilityState::Stale
            )
            && may_attempt_without_evidence(export);
        if !provider_state.is_usable() && !try_live_route {
            reasons.push(format!(
                "export {} provider {} is {} for {}",
                export.id,
                export.provider_node_id,
                provider_state.as_str(),
                request.target
            ));
            continue;
        }

        let mode = match export.bridge_kind {
            BridgeKind::ServiceRelay => NetworkPlacementMode::ServiceRelay,
            BridgeKind::TaskScopedEgress => NetworkPlacementMode::TaskScopedEgress,
            BridgeKind::NetworkGateway => NetworkPlacementMode::NetworkGateway,
        };
        let tier_rank = match export.bridge_kind {
            BridgeKind::ServiceRelay => 0,
            BridgeKind::TaskScopedEgress => 1,
            BridgeKind::NetworkGateway => 2,
        };
        let state_rank = match provider_state {
            ReachabilityState::Reachable => 0,
            ReachabilityState::Degraded => 1,
            _ => 2,
        };
        let pref_rank = request
            .preferred_provider_nodes
            .iter()
            .position(|node| node == &export.provider_node_id)
            .unwrap_or(usize::MAX);
        let latency = topology
            .observation(&export.provider_node_id, &export.target)
            .and_then(|obs| obs.latency_ms)
            .unwrap_or(f64::INFINITY);

        candidates.push((
            tier_rank,
            state_rank,
            pref_rank,
            latency,
            NetworkPlacementDecision {
                mode,
                provider_node_id: export.provider_node_id.clone(),
                export_id: Some(export.id.clone()),
                grant_id,
                target: request.target.clone(),
                reachability_state: provider_state,
                hops: 1,
                reasons: vec![format!(
                    "authorized single-hop {:?} via {} (export {})",
                    mode, export.provider_node_id, export.id
                )],
            },
        ));
    }

    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.total_cmp(&b.3))
            .then_with(|| a.4.provider_node_id.cmp(&b.4.provider_node_id))
            .then_with(|| a.4.export_id.cmp(&b.4.export_id))
    });

    if let Some((_, _, _, _, winner)) = candidates.into_iter().next() {
        return Ok(winner);
    }

    let code = if data_residency_blocked {
        codes::DATA_RESIDENCY_DENIED
    } else if policy_blocked {
        codes::POLICY_DENIED
    } else if auth_blocked {
        codes::AUTH_REQUIRED
    } else {
        codes::NETWORK_UNAVAILABLE
    };
    Err(FabricError::new(
        code,
        format!(
            "no authorized network path from {} to {}",
            request.consumer_node_id, request.target
        ),
    )
    .with_reasons(reasons))
}
