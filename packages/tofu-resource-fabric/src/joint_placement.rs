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
use crate::placement::{place, place_where, PlacementDecision, PlacementRequest};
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
    /// Minimum observed free GiB across the node, not a single-device fit guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_accelerator_free_gib: Option<f64>,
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

pub fn check_runtime_requirements(
    inventory: &Inventory,
    node: &NodeId,
    required: &BTreeSet<String>,
    now: f64,
) -> std::result::Result<(), String> {
    if required.is_empty() {
        return Ok(());
    }
    let manifest = inventory
        .manifest(node)
        .filter(|manifest| !manifest.is_expired(now));
    let missing: Vec<_> = required
        .iter()
        .filter(|runtime| !manifest.is_some_and(|manifest| manifest.has_toolchain(runtime)))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "node {node} lacks required runtime evidence: {}",
            missing.join(", ")
        ))
    }
}

pub fn check_accelerator_vram(
    inventory: &Inventory,
    node: &NodeId,
    min_free_gib: Option<f64>,
    now: f64,
) -> std::result::Result<(), String> {
    let Some(required_gib) = min_free_gib.filter(|v| v.is_finite() && *v > 0.0) else {
        return Ok(());
    };
    // A delta can renew the manifest without replacing its dynamic sample.
    let observed_free = inventory
        .manifest(node)
        .filter(|manifest| !manifest.is_expired(now))
        .and_then(|manifest| {
            let sample = manifest.dynamic_state.as_ref()?;
            let expires_at = sample.observed_at + manifest.inventory.ttl_seconds;
            if !expires_at.is_finite() || sample.observed_at > now || now > expires_at {
                return None;
            }
            sample.accelerator_free_gib
        })
        .filter(|free| free.is_finite() && *free >= 0.0);
    match observed_free {
        Some(avail) if avail >= required_gib => Ok(()),
        Some(avail) => Err(format!(
            "node {node} has {avail:.1} GiB free accelerator VRAM, below required {required_gib:.1} GiB"
        )),
        None => Err(format!(
            "node {node} has no accelerator VRAM telemetry valid now (required {required_gib:.1} GiB)"
        )),
    }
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

    let execution = request
        .execution
        .as_ref()
        .map(|req| {
            place_where(inventory, req, now, |node| {
                check_runtime_requirements(inventory, &node.id, &request.required_runtimes, now)?;
                check_accelerator_vram(inventory, &node.id, request.min_accelerator_free_gib, now)
            })
        })
        .transpose()?;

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
                        let is_infer_resource = |r: &crate::domain::Resource| {
                            matches!(
                                r.kind,
                                crate::domain::ResourceKind::ModelService
                                    | crate::domain::ResourceKind::Service
                            )
                        };
                        let had_model = node.resources.iter().any(is_infer_resource);
                        if had_model {
                            denied_reasons.push(format!(
                                "model node {} excluded by data residency ({:?})",
                                node.id, residency.data_classification
                            ));
                        }
                        node.resources.retain(|r| !is_infer_resource(r));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{AccessKind, Health};
    use crate::discovery::{
        AcceleratorFact, ComputeFacts, DiscoverySource, DiscoveryState, DynamicState,
        InventoryMeta, ManifestNodeKind, NodeIdentityFacts, NodeManifest, RuntimeFacts,
        ToolchainFact,
    };
    use crate::fixtures::{fixture_inventory, now};
    use crate::network::reachability::{EvidenceSource, NetworkObservation, ReachabilityState};
    use crate::policy::{OperationKind, PlacementMode, PlacementPolicy};
    use crate::service::{Environment, ServiceEntry};
    use std::collections::BTreeMap;

    fn backend_manifest(collected_at: f64, free_gib: Option<f64>) -> NodeManifest {
        NodeManifest {
            schema: "tofu.node-manifest/v1".into(),
            protocol: None,
            node: NodeIdentityFacts {
                id: NodeId::parse("backend-server").unwrap(),
                name: "Backend".into(),
                kind: ManifestNodeKind::Server,
                platform: "linux".into(),
                architecture: "x86_64".into(),
                boot_id: None,
                home_id: Some(NodeId::parse("home").unwrap()),
            },
            inventory: InventoryMeta {
                generation: 1,
                discovery_state: DiscoveryState::Complete,
                discovery_source: DiscoverySource::Native,
                collected_at,
                ttl_seconds: 120.0,
            },
            compute: Some(ComputeFacts {
                cpu_cores: Some(8),
                memory_gib: Some(32.0),
                accelerators: vec![AcceleratorFact {
                    kind: "cuda".into(),
                    model: Some("L4".into()),
                    count: 1,
                    memory_gib_per_device: Some(24.0),
                }],
            }),
            storage: None,
            runtime: Some(RuntimeFacts {
                toolchains: BTreeMap::from([(
                    "python".into(),
                    ToolchainFact {
                        available: true,
                        version: Some("3.12".into()),
                    },
                )]),
                shells: vec!["sh".into()],
            }),
            network: None,
            models: Vec::new(),
            services: Vec::new(),
            interaction: None,
            dynamic_state: free_gib.map(|v| DynamicState {
                cpu_load_1m: None,
                memory_available_gib: None,
                accelerator_free_gib: Some(v),
                active_tasks: None,
                observed_at: collected_at,
            }),
            capabilities: BTreeSet::new(),
            policy: None,
        }
    }

    #[test]
    fn joint_execution_requires_fresh_node_free_vram_only_when_requested() {
        let mut inv = fixture_inventory();
        let mut manifest = backend_manifest(now(), None);
        manifest.compute.as_mut().unwrap().accelerators[0].count = 2;
        inv.manifests.push(manifest);
        let mut request: JointPlacementRequest = serde_json::from_value(serde_json::json!({
            "execution": {
                "policy": {"mode": "pinned", "node_id": "backend-server"},
                "operation": "execute", "workspace_id": inv.workspaces[0].id, "path": "backend/"
            }
        }))
        .unwrap();
        let backend = NodeId::parse("backend-server").unwrap();
        assert_eq!(
            place_joint(&inv, &request, now())
                .unwrap()
                .execution
                .unwrap()
                .node_id,
            backend
        );
        request.min_accelerator_free_gib = Some(32.0);
        let refused = |inv: &Inventory, at, reason: &str| {
            let err = place_joint(inv, &request, at).unwrap_err();
            assert_eq!(err.code, codes::NO_CANDIDATE);
            assert!(err.reasons.iter().any(|r| r.contains(reason)), "{err:?}");
        };
        // Two installed 24 GiB cards say nothing about current free memory.
        let unknown = "no accelerator VRAM telemetry";
        refused(&inv, now(), unknown);
        let mut sample = backend_manifest(now(), Some(0.0)).dynamic_state.unwrap();
        for (value, reason) in [
            (None, unknown),
            (Some(0.0), "0.0 GiB free accelerator VRAM"),
            (Some(16.0), "16.0 GiB free accelerator VRAM"),
            (Some(-1.0), unknown),
            (Some(f64::INFINITY), unknown),
        ] {
            sample.accelerator_free_gib = value;
            inv.manifests[0].dynamic_state = Some(sample.clone());
            refused(&inv, now(), reason);
        }
        // The reported node aggregate is compared once, not per card.
        sample.accelerator_free_gib = Some(32.0);
        sample.observed_at = now() + 1.0;
        inv.manifests[0].dynamic_state = Some(sample.clone());
        refused(&inv, now(), unknown);
        sample.observed_at = now();
        inv.manifests[0].dynamic_state = Some(sample);
        assert_eq!(
            place_joint(&inv, &request, now() + 120.0)
                .unwrap()
                .execution
                .unwrap()
                .node_id,
            backend
        );
        refused(&inv, now() + 121.0, unknown);
        // A manifest-only delta must not refresh an old observation.
        inv.manifests[0].inventory.collected_at = now() + 121.0;
        refused(&inv, now() + 121.0, unknown);
    }

    #[test]
    fn runtime_and_accelerator_vram_checks_respect_dynamic_state_and_expiry() {
        let mut inv = fixture_inventory();
        let backend = NodeId::parse("backend-server").unwrap();
        let req_py = BTreeSet::from(["python".to_string()]);

        // Without manifest -> refused.
        assert!(check_runtime_requirements(&inv, &backend, &req_py, now())
            .unwrap_err()
            .contains("lacks required runtime evidence: python"));
        assert!(check_accelerator_vram(&inv, &backend, Some(16.0), now())
            .unwrap_err()
            .contains("no accelerator VRAM telemetry"));

        // Fresh manifest with dynamic_state.accelerator_free_gib = 12.0 passes 12.0, fails 16.0.
        inv.manifests.push(backend_manifest(now(), Some(12.0)));
        assert_eq!(
            check_runtime_requirements(&inv, &backend, &req_py, now()),
            Ok(())
        );
        assert_eq!(
            check_accelerator_vram(&inv, &backend, Some(12.0), now()),
            Ok(())
        );
        assert!(check_accelerator_vram(&inv, &backend, Some(16.0), now())
            .unwrap_err()
            .contains("12.0 GiB free accelerator VRAM"));

        // Expired manifest (now + 200 > ttl 120) no longer satisfies requirements.
        assert!(
            check_runtime_requirements(&inv, &backend, &req_py, now() + 200.0)
                .unwrap_err()
                .contains("lacks required runtime evidence")
        );
    }

    #[test]
    fn place_joint_enforces_model_data_residency_and_service_health_boundaries() {
        let mut inv = fixture_inventory();
        inv.manifests.push(backend_manifest(now(), Some(18.0)));
        inv.network_observations.push(NetworkObservation {
            source_node_id: NodeId::parse("home").unwrap(),
            target: "https://pypi.org".into(),
            access_kind: AccessKind::Local,
            protocol: "https".into(),
            state: ReachabilityState::Reachable,
            evidence_source: EvidenceSource::RealRequest,
            observed_at: now(),
            ttl_seconds: 300.0,
            revision: 1,
            http_status: Some(200),
            latency_ms: Some(5.0),
            detail: None,
        });
        inv.services.push(ServiceEntry {
            id: ServiceId::parse("postgres").unwrap(),
            node_id: NodeId::parse("backend-server").unwrap(),
            workspace_id: None,
            revision: None,
            endpoint_ref: Some("tcp://db.internal:5432".into()),
            protocol: "tcp".into(),
            environment: Environment::Test,
            health: Health::Healthy,
            dependencies: Vec::new(),
        });

        let model_req = PlacementRequest {
            policy: PlacementPolicy {
                mode: PlacementMode::AnyEligible,
                node_id: None,
                capability: None,
            },
            operation: OperationKind::Infer,
            required_capabilities: BTreeSet::new(),
            workspace_id: None,
            path: None,
            resource_id: None,
            preferred_nodes: Vec::new(),
            required_labels: BTreeSet::new(),
            signals: BTreeMap::new(),
        };

        // Full 5D joint placement succeeds when residency allows "gpu".
        let decision = place_joint(
            &inv,
            &JointPlacementRequest {
                storage: None,
                execution: Some(PlacementRequest {
                    policy: PlacementPolicy {
                        mode: PlacementMode::Pinned,
                        node_id: Some(NodeId::parse("backend-server").unwrap()),
                        capability: None,
                    },
                    operation: OperationKind::Execute,
                    required_capabilities: BTreeSet::new(),
                    workspace_id: Some(inv.workspaces[0].id.clone()),
                    path: Some("backend/".into()),
                    resource_id: None,
                    preferred_nodes: Vec::new(),
                    required_labels: BTreeSet::new(),
                    signals: BTreeMap::new(),
                }),
                required_runtimes: BTreeSet::from(["python".to_string()]),
                min_accelerator_free_gib: Some(16.0),
                model: Some(model_req.clone()),
                model_residency: Some(ModelResidencyConstraint {
                    data_classification: DataClassification::Internal,
                    allowed_node_labels: BTreeSet::from(["gpu".to_string()]),
                    forbidden_node_labels: BTreeSet::from(["external".to_string()]),
                }),
                network: Some(NetworkPlacementRequest {
                    task_id: None,
                    task_scope: None,
                    consumer_node_id: NodeId::parse("home").unwrap(),
                    home_id: None,
                    target: "https://pypi.org".into(),
                    protocol: "https".into(),
                    configured_proxy_available: false,
                    data_classification: DataClassification::Public,
                    requires_source_egress: false,
                    preferred_provider_nodes: Vec::new(),
                    excluded_provider_nodes: BTreeSet::new(),
                }),
                service_id: Some(ServiceId::parse("postgres").unwrap()),
            },
            now(),
        )
        .unwrap();
        assert_eq!(
            decision.execution.unwrap().node_id.as_str(),
            "backend-server"
        );
        assert_eq!(decision.model.unwrap().node_id.as_str(), "model-server");
        assert_eq!(decision.service.unwrap().service_id.as_str(), "postgres");

        // Forbidding the "gpu" label excludes model-server and returns DATA_RESIDENCY_DENIED.
        let residency_err = place_joint(
            &inv,
            &JointPlacementRequest {
                storage: None,
                execution: None,
                required_runtimes: BTreeSet::new(),
                min_accelerator_free_gib: None,
                model: Some(model_req),
                model_residency: Some(ModelResidencyConstraint {
                    data_classification: DataClassification::Restricted,
                    allowed_node_labels: BTreeSet::new(),
                    forbidden_node_labels: BTreeSet::from(["gpu".to_string()]),
                }),
                network: None,
                service_id: None,
            },
            now(),
        )
        .unwrap_err();
        assert_eq!(residency_err.code, codes::DATA_RESIDENCY_DENIED);

        // Unknown service, unhealthy service, and offline hosting node return exact typed codes.
        assert_eq!(
            place_joint(
                &inv,
                &JointPlacementRequest {
                    storage: None,
                    execution: None,
                    required_runtimes: BTreeSet::new(),
                    min_accelerator_free_gib: None,
                    model: None,
                    model_residency: None,
                    network: None,
                    service_id: Some(ServiceId::parse("missing").unwrap()),
                },
                now(),
            )
            .unwrap_err()
            .code,
            codes::UNKNOWN_SERVICE
        );

        inv.services[0].health = Health::Offline;
        assert_eq!(
            place_joint(
                &inv,
                &JointPlacementRequest {
                    storage: None,
                    execution: None,
                    required_runtimes: BTreeSet::new(),
                    min_accelerator_free_gib: None,
                    model: None,
                    model_residency: None,
                    network: None,
                    service_id: Some(ServiceId::parse("postgres").unwrap()),
                },
                now(),
            )
            .unwrap_err()
            .code,
            codes::SERVICE_UNHEALTHY
        );

        inv.services[0].health = Health::Healthy;
        let be_idx = inv
            .nodes
            .iter()
            .position(|n| n.id.as_str() == "backend-server")
            .unwrap();
        for a in &mut inv.nodes[be_idx].access {
            a.health = Health::Offline;
        }
        assert_eq!(
            place_joint(
                &inv,
                &JointPlacementRequest {
                    storage: None,
                    execution: None,
                    required_runtimes: BTreeSet::new(),
                    min_accelerator_free_gib: None,
                    model: None,
                    model_residency: None,
                    network: None,
                    service_id: Some(ServiceId::parse("postgres").unwrap()),
                },
                now(),
            )
            .unwrap_err()
            .code,
            codes::NODE_OFFLINE
        );
    }

    #[test]
    fn model_residency_also_excludes_service_kind_inference_resources() {
        let mut inv = fixture_inventory();
        // Change the external GPU model resource kind from ModelService to Service while keeping
        // MODEL_INVOKE capability — `OperationKind::Infer` matches both ModelService and Service.
        for node in &mut inv.nodes {
            if node.id.as_str() == "gpu-server" {
                node.labels.insert("external_cloud".into());
                for res in &mut node.resources {
                    if res.kind == crate::domain::ResourceKind::ModelService {
                        res.kind = crate::domain::ResourceKind::Service;
                    }
                }
            }
        }
        let err = place_joint(
            &inv,
            &JointPlacementRequest {
                storage: None,
                execution: None,
                required_runtimes: BTreeSet::new(),
                min_accelerator_free_gib: None,
                model: Some(PlacementRequest {
                    policy: PlacementPolicy {
                        mode: PlacementMode::AnyEligible,
                        node_id: None,
                        capability: None,
                    },
                    operation: OperationKind::Infer,
                    required_capabilities: BTreeSet::new(),
                    workspace_id: None,
                    path: None,
                    resource_id: None,
                    preferred_nodes: Vec::new(),
                    required_labels: BTreeSet::new(),
                    signals: BTreeMap::new(),
                }),
                model_residency: Some(ModelResidencyConstraint {
                    data_classification: DataClassification::Restricted,
                    allowed_node_labels: BTreeSet::from(["internal_only".into()]),
                    forbidden_node_labels: BTreeSet::from(["external_cloud".into()]),
                }),
                network: None,
                service_id: None,
            },
            now(),
        )
        .unwrap_err();
        assert_eq!(err.code, codes::DATA_RESIDENCY_DENIED);
    }
}
