//! Five-dimensional joint resource placement (Resource Fabric 2.0 §7).
//!
//! Coordinates:
//! 1. Storage routing (where files live — workspace affinity / shared filesystem)
//! 2. Execution routing (where commands/tests run — runtime + accelerator match)
//! 3. Model routing (which model service infers — honors data residency!)
//! 4. Network routing (which node reaches external targets — direct or single-hop relay)
//! 5. Service routing (which registered service instance handles a dependency)
//!
//! Delegates each dimension to its single existing authority (`placement::place`,
//! `network::placement::place_network`, `service::Topology`) without duplicating
//! scoring or authorization rules.

use crate::domain::Inventory;
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ServiceId};
use crate::network::placement::{place_network, NetworkPlacementDecision, NetworkPlacementRequest};
use crate::network::service_exports::DataClassification;
use crate::placement::{place, PlacementDecision, PlacementRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelResidencyConstraint {
    pub data_classification: DataClassification,
    /// Nodes/environments allowed to see this data (e.g. `["internal", "local"]`).
    /// When non-empty, model candidates must carry at least one matching label.
    #[serde(default)]
    pub allowed_node_labels: BTreeSet<String>,
    /// Explicitly forbidden node labels (e.g. `["external"]` for restricted source).
    #[serde(default)]
    pub forbidden_node_labels: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointPlacementRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<PlacementRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<PlacementRequest>,
    /// Required toolchains from `NodeManifest.runtime` (e.g. `["python", "cuda"]`).
    #[serde(default)]
    pub required_runtimes: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<PlacementRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_residency: Option<ModelResidencyConstraint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkPlacementRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<ServiceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePlacementDecision {
    pub service_id: ServiceId,
    pub node_id: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_ref: Option<String>,
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointPlacementDecision {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<PlacementDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<PlacementDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<PlacementDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkPlacementDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServicePlacementDecision>,
}

/// Resolve all requested dimensions jointly while preserving every hard boundary.
pub fn place_joint(
    inventory: &Inventory,
    request: &JointPlacementRequest,
    now: f64,
) -> Result<JointPlacementDecision> {
    let storage = match &request.storage {
        Some(req) => Some(place(inventory, req, now)?),
        None => None,
    };

    let execution = match &request.execution {
        Some(req) => {
            let decision = place(inventory, req, now)?;
            if !request.required_runtimes.is_empty() {
                let manifest = inventory.manifest(&decision.node_id);
                let missing: Vec<String> = request
                    .required_runtimes
                    .iter()
                    .filter(|rt| !manifest.is_some_and(|m| m.has_toolchain(rt)))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    return Err(FabricError::new(
                        codes::CAPABILITY_MISSING,
                        format!(
                            "execution node {} lacks required runtimes: {}",
                            decision.node_id,
                            missing.join(", ")
                        ),
                    )
                    .with_reasons(missing));
                }
            }
            Some(decision)
        }
        None => None,
    };

    let model = match &request.model {
        Some(req) => {
            if let Some(residency) = &request.model_residency {
                // Filter the view of model candidates to those honoring data residency!
                // Never allow sensitive internal source to escape to a forbidden/external model
                // even when that external model has a higher score.
                let mut filtered = inventory.clone();
                let mut denied_reasons = Vec::new();
                for node in &mut filtered.nodes {
                    let forbidden = residency
                        .forbidden_node_labels
                        .iter()
                        .any(|label| node.labels.contains(label));
                    let missing_allowed = !residency.allowed_node_labels.is_empty()
                        && !residency
                            .allowed_node_labels
                            .iter()
                            .any(|label| node.labels.contains(label));
                    if forbidden || missing_allowed {
                        let had_model = node
                            .resources
                            .iter()
                            .any(|r| r.kind == crate::domain::ResourceKind::ModelService);
                        if had_model {
                            denied_reasons.push(format!(
                                "model node {} excluded by data residency ({:?})",
                                node.id, residency.data_classification
                            ));
                        }
                        node.resources
                            .retain(|r| r.kind != crate::domain::ResourceKind::ModelService);
                    }
                }
                match place(&filtered, req, now) {
                    Ok(decision) => Some(decision),
                    Err(mut err) => {
                        if !denied_reasons.is_empty() {
                            err.code = codes::DATA_RESIDENCY_DENIED.into();
                            err.reasons.extend(denied_reasons);
                        }
                        return Err(err);
                    }
                }
            } else {
                Some(place(inventory, req, now)?)
            }
        }
        None => None,
    };

    let network = match &request.network {
        Some(req) => Some(place_network(inventory, req, now)?),
        None => None,
    };

    let service = match &request.service_id {
        Some(service_id) => {
            let entry = inventory
                .services
                .iter()
                .find(|s| &s.id == service_id)
                .ok_or_else(|| {
                    FabricError::new(
                        codes::UNKNOWN_SERVICE,
                        format!("service {service_id} is not registered"),
                    )
                })?;
            if !entry.health.is_usable() {
                return Err(FabricError::new(
                    codes::SERVICE_UNHEALTHY,
                    format!("service {service_id} on {} is unhealthy", entry.node_id),
                ));
            }
            if !inventory
                .node(&entry.node_id)
                .is_some_and(|n| n.is_reachable())
            {
                return Err(FabricError::new(
                    codes::NODE_OFFLINE,
                    format!(
                        "node {} hosting service {service_id} is offline",
                        entry.node_id
                    ),
                ));
            }
            Some(ServicePlacementDecision {
                service_id: entry.id.clone(),
                node_id: entry.node_id.clone(),
                endpoint_ref: entry.endpoint_ref.clone(),
                protocol: entry.protocol.clone(),
            })
        }
        None => None,
    };

    Ok(JointPlacementDecision {
        storage,
        execution,
        model,
        network,
        service,
    })
}
