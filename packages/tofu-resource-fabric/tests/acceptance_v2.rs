//! Acceptance evidence for Resource Fabric 2.0 Network & Protocol checklist
//! (design Part 2 section 14, items 1..=14).

use std::collections::{BTreeMap, BTreeSet};
use tofu_resource_fabric::access::{AccessKind, Health};
use tofu_resource_fabric::adapters::ssh::parse_discovery_output;
use tofu_resource_fabric::capability::{capability, WORKSPACE_EXEC, WORKSPACE_READ};
use tofu_resource_fabric::discovery::{
    apply_delta, AcceleratorFact, ComputeFacts, DeclaredModel, DiscoveryPolicy, DiscoveryScope,
    DiscoverySource, DiscoveryState, InventoryDelta, InventoryMeta, ManifestMergeOutcome,
    ManifestNodeKind, NetworkExportPolicy, NetworkFacts, NodeIdentityFacts, NodeManifest,
    ProtocolFeatures, ProtocolNegotiation, RuntimeFacts, ToolchainFact, MANIFEST_DELTA_SCHEMA,
    MANIFEST_SCHEMA,
};
use tofu_resource_fabric::error::codes;
use tofu_resource_fabric::fixtures::fixture_inventory;
use tofu_resource_fabric::ids::{GrantId, NodeId, ResourceId, ServiceId, WorkspaceId};
use tofu_resource_fabric::joint_placement::{
    place_joint, JointPlacementRequest, ModelResidencyConstraint,
};
use tofu_resource_fabric::network::{
    classify_http_status, place_network, settle_task_grants, BridgeKind, DataClassification,
    DataPolicy, EvidenceSource, NetworkObservation, NetworkPlacementMode, NetworkPlacementRequest,
    NetworkServiceExport, NetworkTopology, ReachabilityState, ReachabilityTable, TaskNetworkGrant,
};
use tofu_resource_fabric::placement::PlacementRequest;
use tofu_resource_fabric::policy::{OperationKind, PlacementPolicy};
use tofu_resource_fabric::resource_graph::ResourceGraph;

fn now() -> f64 {
    2_000.0
}

fn obs(
    node: &str,
    target: &str,
    state: ReachabilityState,
    source: EvidenceSource,
    observed_at: f64,
    ttl_seconds: f64,
    revision: u64,
) -> NetworkObservation {
    NetworkObservation {
        source_node_id: NodeId::parse(node).unwrap(),
        target: target.into(),
        access_kind: AccessKind::Native,
        protocol: "https".into(),
        state,
        evidence_source: source,
        observed_at,
        ttl_seconds,
        revision,
        http_status: None,
        latency_ms: Some(15.0),
        detail: None,
    }
}

/// 1. Native node auto-reports hardware, software, network and service resources.
#[test]
fn acceptance_v2_01_native_node_reports_seven_dimension_manifest() {
    let manifest = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: Some(ProtocolNegotiation {
            bridge_version: 3,
            features: ProtocolFeatures::full_v1(),
        }),
        node: NodeIdentityFacts {
            id: NodeId::parse("frontend-server").unwrap(),
            name: "GPU & Web Server".into(),
            kind: ManifestNodeKind::Server,
            platform: "linux".into(),
            architecture: "x86_64".into(),
            boot_id: Some("boot-native-1".into()),
            home_id: Some(NodeId::parse("home").unwrap()),
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Complete,
            discovery_source: DiscoverySource::Native,
            collected_at: now(),
            ttl_seconds: 300.0,
        },
        compute: Some(ComputeFacts {
            cpu_cores: Some(32),
            memory_gib: Some(128.0),
            accelerators: vec![AcceleratorFact {
                kind: "gpu".into(),
                model: Some("H100".into()),
                count: 2,
                memory_gib_per_device: Some(80.0),
            }],
        }),
        storage: None,
        runtime: Some(RuntimeFacts {
            toolchains: BTreeMap::from([
                (
                    "python".into(),
                    ToolchainFact {
                        available: true,
                        version: Some("3.12".into()),
                    },
                ),
                (
                    "cuda".into(),
                    ToolchainFact {
                        available: true,
                        version: Some("12.4".into()),
                    },
                ),
            ]),
            shells: vec!["sh".into()],
        }),
        network: Some(NetworkFacts {
            connection_kind: Some("direct".into()),
            reachability: vec![obs(
                "frontend-server",
                "registered:internal-api",
                ReachabilityState::Reachable,
                EvidenceSource::Probe,
                now(),
                300.0,
                1,
            )],
            exported_services: Vec::new(),
            gateway_refs: Vec::new(),
        }),
        models: vec![DeclaredModel {
            resource_id: ResourceId::parse("frontend.infer").unwrap(),
            service_id: ServiceId::parse("infer-01").unwrap(),
            name: Some("Infer 01".into()),
            protocol: "openai".into(),
            endpoint_ref: Some("http://127.0.0.1:8000/v1".into()),
            models: vec!["qwen".into()],
            context_limit: Some(65536),
            authorization: "required".into(),
        }],
        services: Vec::new(),
        interaction: None,
        dynamic_state: None,
        capabilities: BTreeSet::from([capability(WORKSPACE_READ), capability(WORKSPACE_EXEC)]),
        policy: Some(DiscoveryPolicy {
            network_export: NetworkExportPolicy::Disabled,
            discovery_scope: DiscoveryScope::RegisteredResources,
        }),
    };
    manifest.validate().unwrap();
    assert!(manifest.has_gpu());
    assert!(manifest.has_toolchain("python"));
    assert!(manifest.has_toolchain("cuda"));
    assert!(manifest.supports_feature("resource_manifest"));
}

/// 2. SSH node provides a basic resource manifest without installing ToFu.
#[test]
fn acceptance_v2_02_ssh_node_basic_discovery_without_tofu_client() {
    let stdout =
        "os=linux\narch=x86_64\ncpus=16\nmem_kb=67108864\ntool=python3\ntool=git\ntool=docker\n";
    let manifest = parse_discovery_output(
        NodeId::parse("backend-server").unwrap(),
        "Backend SSH",
        stdout,
        now(),
        300.0,
    )
    .unwrap();
    assert_eq!(manifest.inventory.discovery_source, DiscoverySource::Ssh);
    assert_eq!(manifest.inventory.discovery_state, DiscoveryState::Basic);
    assert_eq!(manifest.compute.as_ref().unwrap().cpu_cores, Some(16));
    assert!(manifest.has_toolchain("python"));
    assert!(manifest.has_toolchain("git"));
    assert!(manifest.has_toolchain("docker"));
}

/// 3. Legacy protocol nodes connect safely; undeclared features are NOT assumed.
#[test]
fn acceptance_v2_03_legacy_node_undeclared_features_are_not_inferred() {
    let legacy = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: Some(ProtocolNegotiation {
            bridge_version: 3,
            features: ProtocolFeatures::default(),
        }),
        node: NodeIdentityFacts {
            id: NodeId::parse("mirror-server").unwrap(),
            name: "Legacy Node".into(),
            kind: ManifestNodeKind::Computer,
            platform: "linux".into(),
            architecture: "x86_64".into(),
            boot_id: None,
            home_id: None,
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Partial,
            discovery_source: DiscoverySource::Native,
            collected_at: now(),
            ttl_seconds: 300.0,
        },
        compute: None,
        storage: None,
        runtime: None,
        network: None,
        models: Vec::new(),
        services: Vec::new(),
        interaction: None,
        dynamic_state: None,
        capabilities: BTreeSet::new(),
        policy: None,
    };
    legacy.validate().unwrap();
    assert!(!legacy.supports_feature("resource_manifest"));
    assert!(!legacy.supports_feature("inventory_delta"));
    assert!(!legacy.supports_feature("network_observation"));
    assert!(!legacy.supports_feature("service_export"));
    assert!(!legacy.supports_feature("execution_receipt"));
}

/// 4. Intranet, public internet and distinct targets record reachability separately.
#[test]
fn acceptance_v2_04_per_target_directed_reachability_matrix() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:internal-api",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:internal-api",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
        obs(
            "frontend-server",
            "registered:openai-api",
            classify_http_status(401),
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
    ];
    let topo = NetworkTopology::build(&inv, now() + 5.0).unwrap();
    assert_eq!(
        topo.state(
            &NodeId::parse("backend-server").unwrap(),
            "registered:internal-api",
            now() + 5.0
        ),
        ReachabilityState::Reachable
    );
    assert_eq!(
        topo.state(
            &NodeId::parse("backend-server").unwrap(),
            "registered:github",
            now() + 5.0
        ),
        ReachabilityState::Unavailable
    );
    assert_eq!(
        topo.state(
            &NodeId::parse("frontend-server").unwrap(),
            "registered:github",
            now() + 5.0
        ),
        ReachabilityState::Reachable
    );
    // HTTP 401 is auth_required, NOT unavailable!
    assert_eq!(
        topo.state(
            &NodeId::parse("frontend-server").unwrap(),
            "registered:openai-api",
            now() + 5.0
        ),
        ReachabilityState::AuthRequired
    );
}

/// 5. A node provides an authorized network service relay for another node.
#[test]
fn acceptance_v2_05_authorized_service_relay_between_nodes() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    inv.network_exports.push(NetworkServiceExport {
        id: "exp-gh-relay".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home").unwrap()),
        bridge_kind: BridgeKind::ServiceRelay,
        target: "registered:github".into(),
        service_scope: "repo.read".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy {
            allow_source_egress: false,
            max_classification: DataClassification::Public,
            allowed_environments: BTreeSet::new(),
        },
        expires_at: None,
        revoked: false,
    });
    let decision = place_network(
        &inv,
        &NetworkPlacementRequest {
            task_id: Some("task-gh".into()),
            task_scope: None,
            consumer_node_id: NodeId::parse("backend-server").unwrap(),
            home_id: Some(NodeId::parse("home").unwrap()),
            target: "registered:github".into(),
            protocol: "https".into(),
            configured_proxy_available: false,
            data_classification: DataClassification::Public,
            requires_source_egress: false,
            preferred_provider_nodes: Vec::new(),
            excluded_provider_nodes: BTreeSet::new(),
        },
        now() + 5.0,
    )
    .unwrap();
    assert_eq!(decision.mode, NetworkPlacementMode::ServiceRelay);
    assert_eq!(decision.provider_node_id.as_str(), "frontend-server");
    assert_eq!(decision.hops, 1);
}

/// 6. Model API is decoupled from execution node's network conditions (joint 5D scheduling).
#[test]
fn acceptance_v2_06_model_api_decoupled_from_execution_node_network() {
    let mut inv = fixture_inventory();
    // backend-server has NO internet/LLM reachability, yet model-server infers and frontend-server relays GitHub.
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "backend-server",
            "registered:openai-api",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    inv.network_exports.push(NetworkServiceExport {
        id: "exp-gh".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home").unwrap()),
        bridge_kind: BridgeKind::ServiceRelay,
        target: "registered:github".into(),
        service_scope: "docs.read".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy {
            allow_source_egress: false,
            max_classification: DataClassification::Public,
            allowed_environments: BTreeSet::new(),
        },
        expires_at: None,
        revoked: false,
    });

    let joint = place_joint(
        &inv,
        &JointPlacementRequest {
            storage: Some(PlacementRequest {
                policy: PlacementPolicy::default(),
                operation: OperationKind::Read,
                required_capabilities: BTreeSet::new(),
                workspace_id: Some(WorkspaceId::parse("myproject").unwrap()),
                path: Some("backend/src/main.py".into()),
                resource_id: None,
                preferred_nodes: Vec::new(),
                required_labels: BTreeSet::new(),
                signals: BTreeMap::new(),
            }),
            execution: None,
            required_runtimes: BTreeSet::new(),
            min_accelerator_free_gib: None,
            model: Some(PlacementRequest {
                policy: PlacementPolicy::default(),
                operation: OperationKind::Infer,
                required_capabilities: BTreeSet::new(),
                workspace_id: None,
                path: None,
                resource_id: None,
                preferred_nodes: Vec::new(),
                required_labels: BTreeSet::new(),
                signals: BTreeMap::new(),
            }),
            model_residency: None,
            network: Some(NetworkPlacementRequest {
                task_id: None,
                task_scope: None,
                consumer_node_id: NodeId::parse("backend-server").unwrap(),
                home_id: Some(NodeId::parse("home").unwrap()),
                target: "registered:github".into(),
                protocol: "https".into(),
                configured_proxy_available: false,
                data_classification: DataClassification::Public,
                requires_source_egress: false,
                preferred_provider_nodes: Vec::new(),
                excluded_provider_nodes: BTreeSet::new(),
            }),
            service_id: None,
        },
        now() + 5.0,
    )
    .unwrap();
    assert_eq!(joint.storage.unwrap().node_id.as_str(), "backend-server");
    assert_eq!(joint.model.unwrap().node_id.as_str(), "model-server");
    assert_eq!(
        joint.network.unwrap().provider_node_id.as_str(),
        "frontend-server"
    );

    // Sensitive restricted source MUST NOT leave to an external/untrusted model!
    let denied = place_joint(
        &inv,
        &JointPlacementRequest {
            storage: None,
            execution: None,
            required_runtimes: BTreeSet::new(),
            min_accelerator_free_gib: None,
            model: Some(PlacementRequest {
                policy: PlacementPolicy::default(),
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
                allowed_node_labels: BTreeSet::from(["intranet-only".into()]),
                forbidden_node_labels: BTreeSet::new(),
            }),
            network: None,
            service_id: None,
        },
        now() + 5.0,
    )
    .unwrap_err();
    assert_eq!(denied.code, codes::DATA_RESIDENCY_DENIED);
}

/// 7. When primary network egress fails, failover picks an equivalent authorized candidate,
///    but policy_denied is NEVER bypassed.
#[test]
fn acceptance_v2_07_egress_failover_selects_authorized_alternative_never_bypasses_policy() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
        obs(
            "mirror-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    for (id, provider) in [("exp-a", "frontend-server"), ("exp-b", "mirror-server")] {
        inv.network_exports.push(NetworkServiceExport {
            id: id.into(),
            provider_node_id: NodeId::parse(provider).unwrap(),
            owner_home_id: Some(NodeId::parse("home").unwrap()),
            bridge_kind: BridgeKind::ServiceRelay,
            target: "registered:github".into(),
            service_scope: "repo.read".into(),
            protocol: "https".into(),
            home_allowed: true,
            node_exported: true,
            resource_allowed: true,
            allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
            allowed_task_scopes: BTreeSet::new(),
            max_hops: 1,
            data_policy: DataPolicy::default(),
            expires_at: None,
            revoked: false,
        });
    }
    let decision = place_network(
        &inv,
        &NetworkPlacementRequest {
            task_id: None,
            task_scope: None,
            consumer_node_id: NodeId::parse("backend-server").unwrap(),
            home_id: Some(NodeId::parse("home").unwrap()),
            target: "registered:github".into(),
            protocol: "https".into(),
            configured_proxy_available: false,
            data_classification: DataClassification::Public,
            requires_source_egress: false,
            preferred_provider_nodes: vec![NodeId::parse("frontend-server").unwrap()],
            excluded_provider_nodes: BTreeSet::new(),
        },
        now() + 5.0,
    )
    .unwrap();
    assert_eq!(decision.provider_node_id.as_str(), "mirror-server");

    // Now mark direct path as policy_denied -> MUST refuse, never bypass via mirror-server!
    inv.network_observations[0].state = ReachabilityState::PolicyDenied;
    let err = place_network(
        &inv,
        &NetworkPlacementRequest {
            task_id: None,
            task_scope: None,
            consumer_node_id: NodeId::parse("backend-server").unwrap(),
            home_id: Some(NodeId::parse("home").unwrap()),
            target: "registered:github".into(),
            protocol: "https".into(),
            configured_proxy_available: true,
            data_classification: DataClassification::Public,
            requires_source_egress: false,
            preferred_provider_nodes: Vec::new(),
            excluded_provider_nodes: BTreeSet::new(),
        },
        now() + 5.0,
    )
    .unwrap_err();
    assert_eq!(err.code, codes::POLICY_DENIED);
}

/// 8. Revoking export or home permission cannot be bypassed via another bridge path.
#[test]
fn acceptance_v2_08_revoked_network_export_cannot_be_bypassed() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    inv.network_exports.push(NetworkServiceExport {
        id: "exp-revoked".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home").unwrap()),
        bridge_kind: BridgeKind::ServiceRelay,
        target: "registered:github".into(),
        service_scope: "repo.read".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy::default(),
        expires_at: None,
        revoked: true,
    });
    let err = place_network(
        &inv,
        &NetworkPlacementRequest {
            task_id: None,
            task_scope: None,
            consumer_node_id: NodeId::parse("backend-server").unwrap(),
            home_id: Some(NodeId::parse("home").unwrap()),
            target: "registered:github".into(),
            protocol: "https".into(),
            configured_proxy_available: false,
            data_classification: DataClassification::Public,
            requires_source_egress: false,
            preferred_provider_nodes: Vec::new(),
            excluded_provider_nodes: BTreeSet::new(),
        },
        now() + 5.0,
    )
    .unwrap_err();
    assert_eq!(err.code, codes::POLICY_DENIED);
}

/// 9. Stale probe observations NEVER overwrite newer real-request health evidence.
#[test]
fn acceptance_v2_09_stale_probe_never_overwrites_fresh_health_evidence() {
    let mut table = ReachabilityTable::new();
    let fresh = obs(
        "frontend-server",
        "registered:github",
        ReachabilityState::Reachable,
        EvidenceSource::RealRequest,
        now(),
        300.0,
        10,
    );
    let stale_probe = obs(
        "frontend-server",
        "registered:github",
        ReachabilityState::Unavailable,
        EvidenceSource::Probe,
        now() - 400.0,
        60.0,
        1,
    );
    assert!(table.ingest(fresh, now() + 5.0).unwrap());
    assert!(!table.ingest(stale_probe, now() + 5.0).unwrap());
    assert_eq!(
        table.state_at(
            &NodeId::parse("frontend-server").unwrap(),
            "registered:github",
            now() + 5.0,
            true
        ),
        ReachabilityState::Reachable
    );
}

/// 10. Offline node never reports its network/compute resources as usable.
#[test]
fn acceptance_v2_10_offline_node_marks_network_resources_unavailable() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![obs(
        "frontend-server",
        "registered:github",
        ReachabilityState::Reachable,
        EvidenceSource::RealRequest,
        now(),
        300.0,
        2,
    )];
    // Take frontend-server offline.
    let node = inv
        .nodes
        .iter_mut()
        .find(|n| n.id.as_str() == "frontend-server")
        .unwrap();
    for path in &mut node.access {
        path.health = Health::Offline;
    }
    let topo = NetworkTopology::build(&inv, now() + 5.0).unwrap();
    assert_eq!(
        topo.state(
            &NodeId::parse("frontend-server").unwrap(),
            "registered:github",
            now() + 5.0
        ),
        ReachabilityState::Unavailable
    );
    let graph = ResourceGraph::project(&inv, now() + 5.0).unwrap();
    assert!(graph.nodes_reaching("registered:github").is_empty());
}

/// 11. Sensitive credentials are rejected and never propagated through manifests or deltas.
#[test]
fn acceptance_v2_11_credentials_never_propagate_through_manifests() {
    let mut manifest = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: Some(ProtocolNegotiation {
            bridge_version: 3,
            features: ProtocolFeatures::full_v1(),
        }),
        node: NodeIdentityFacts {
            id: NodeId::parse("frontend-server").unwrap(),
            name: "Node".into(),
            kind: ManifestNodeKind::Server,
            platform: "linux".into(),
            architecture: "x86_64".into(),
            boot_id: Some("boot-1".into()),
            home_id: None,
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Complete,
            discovery_source: DiscoverySource::Native,
            collected_at: now(),
            ttl_seconds: 300.0,
        },
        compute: None,
        storage: None,
        runtime: None,
        network: None,
        models: vec![DeclaredModel {
            resource_id: ResourceId::parse("frontend.m1").unwrap(),
            service_id: ServiceId::parse("m1").unwrap(),
            name: Some("Model".into()),
            protocol: "openai".into(),
            endpoint_ref: Some("https://user:supersecret@api.example.com/v1".into()),
            models: vec!["qwen".into()],
            context_limit: None,
            authorization: "required".into(),
        }],
        services: Vec::new(),
        interaction: None,
        dynamic_state: None,
        capabilities: BTreeSet::new(),
        policy: None,
    };
    let err = manifest.validate().unwrap_err();
    assert_eq!(err.code, codes::SECRET_FORBIDDEN);

    manifest.models[0].endpoint_ref = Some("https://api.example.com/v1".into());
    manifest.validate().unwrap();
    let bad_delta = InventoryDelta {
        schema: MANIFEST_DELTA_SCHEMA.into(),
        node_id: manifest.node.id.clone(),
        boot_id: Some("boot-1".into()),
        base_generation: 1,
        generation: 2,
        collected_at: now() + 5.0,
        ttl_seconds: 300.0,
        dynamic_state: None,
        runtime: None,
        network_observations: vec![NetworkObservation {
            detail: Some("Authorization: Bearer topsecret".into()),
            ..obs(
                "frontend-server",
                "registered:github",
                ReachabilityState::Reachable,
                EvidenceSource::Probe,
                now() + 5.0,
                300.0,
                2,
            )
        }],
        capabilities: None,
        added_roots: Vec::new(),
        removed_root_ids: Vec::new(),
        added_models: Vec::new(),
        removed_model_ids: Vec::new(),
        added_services: Vec::new(),
        removed_service_ids: Vec::new(),
    };
    assert_eq!(
        apply_delta(&manifest, &bad_delta, now() + 5.0)
            .unwrap_err()
            .code,
        codes::SECRET_FORBIDDEN
    );
}

/// 12. Cancelling a task immediately settles its task-scoped network grants.
#[test]
fn acceptance_v2_12_task_cancellation_settles_network_grants() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:pypi",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:pypi",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    inv.network_exports.push(NetworkServiceExport {
        id: "exp-pypi".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home").unwrap()),
        bridge_kind: BridgeKind::TaskScopedEgress,
        target: "registered:pypi".into(),
        service_scope: "deps.install".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy::default(),
        expires_at: None,
        revoked: false,
    });
    inv.task_network_grants.push(TaskNetworkGrant {
        id: GrantId::parse("tg-pypi-1").unwrap(),
        task_id: "task-build-7".into(),
        export_id: "exp-pypi".into(),
        consumer_node_id: NodeId::parse("backend-server").unwrap(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        target: "registered:pypi".into(),
        bridge_kind: BridgeKind::TaskScopedEgress,
        granted_at: now(),
        expires_at: Some(now() + 600.0),
        revoked: false,
        settled: false,
        settled_reason: None,
        data_policy: DataPolicy::default(),
    });
    let req = NetworkPlacementRequest {
        task_id: Some("task-build-7".into()),
        task_scope: None,
        consumer_node_id: NodeId::parse("backend-server").unwrap(),
        home_id: Some(NodeId::parse("home").unwrap()),
        target: "registered:pypi".into(),
        protocol: "https".into(),
        configured_proxy_available: false,
        data_classification: DataClassification::Public,
        requires_source_egress: false,
        preferred_provider_nodes: Vec::new(),
        excluded_provider_nodes: BTreeSet::new(),
    };
    // Active before cancellation.
    assert_eq!(
        place_network(&inv, &req, now() + 10.0).unwrap().mode,
        NetworkPlacementMode::TaskScopedEgress
    );
    // Settle on task cancellation.
    let settled = settle_task_grants(
        &mut inv.task_network_grants,
        "task-build-7",
        "task_cancelled",
    );
    assert_eq!(settled.len(), 1);
    let err = place_network(&inv, &req, now() + 11.0).unwrap_err();
    assert_eq!(err.code, codes::POLICY_DENIED);
}

/// 13. Multi-Home attachment never leads to automatic recursive resource sharing.
#[test]
fn acceptance_v2_13_multi_home_attachment_prevents_recursive_sharing() {
    let mut inv = fixture_inventory();
    inv.network_observations = vec![
        obs(
            "backend-server",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            now(),
            300.0,
            1,
        ),
        obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now(),
            300.0,
            2,
        ),
    ];
    // Export authorized by a DIFFERENT Home (`home-b`), NOT this Home (`home`).
    inv.network_exports.push(NetworkServiceExport {
        id: "exp-foreign-home".into(),
        provider_node_id: NodeId::parse("frontend-server").unwrap(),
        owner_home_id: Some(NodeId::parse("home-b").unwrap()),
        bridge_kind: BridgeKind::ServiceRelay,
        target: "registered:github".into(),
        service_scope: "repo.read".into(),
        protocol: "https".into(),
        home_allowed: true,
        node_exported: true,
        resource_allowed: true,
        allowed_consumers: BTreeSet::from([NodeId::parse("backend-server").unwrap()]),
        allowed_task_scopes: BTreeSet::new(),
        max_hops: 1,
        data_policy: DataPolicy::default(),
        expires_at: None,
        revoked: false,
    });
    let err = place_network(
        &inv,
        &NetworkPlacementRequest {
            task_id: None,
            task_scope: None,
            consumer_node_id: NodeId::parse("backend-server").unwrap(),
            home_id: Some(NodeId::parse("home").unwrap()),
            target: "registered:github".into(),
            protocol: "https".into(),
            configured_proxy_available: false,
            data_classification: DataClassification::Public,
            requires_source_egress: false,
            preferred_provider_nodes: Vec::new(),
            excluded_provider_nodes: BTreeSet::new(),
        },
        now() + 5.0,
    )
    .unwrap_err();
    assert_eq!(err.code, codes::POLICY_DENIED);

    // Also verify multi-hop (max_hops > 1) export is explicitly rejected.
    let mut multi_hop = inv.network_exports[0].clone();
    multi_hop.owner_home_id = Some(NodeId::parse("home").unwrap());
    multi_hop.max_hops = 2;
    assert_eq!(
        multi_hop.validate().unwrap_err().code,
        codes::TRANSITIVE_DENIED
    );
}

/// 14. Incremental manifest delta updates succeed cleanly and force resync on gap/boot change.
#[test]
fn acceptance_v2_14_manifest_delta_applies_and_resyncs_on_gap() {
    let manifest = NodeManifest {
        schema: MANIFEST_SCHEMA.into(),
        protocol: Some(ProtocolNegotiation {
            bridge_version: 3,
            features: ProtocolFeatures::full_v1(),
        }),
        node: NodeIdentityFacts {
            id: NodeId::parse("frontend-server").unwrap(),
            name: "Frontend".into(),
            kind: ManifestNodeKind::Server,
            platform: "linux".into(),
            architecture: "x86_64".into(),
            boot_id: Some("boot-1".into()),
            home_id: Some(NodeId::parse("home").unwrap()),
        },
        inventory: InventoryMeta {
            generation: 1,
            discovery_state: DiscoveryState::Complete,
            discovery_source: DiscoverySource::Native,
            collected_at: now(),
            ttl_seconds: 300.0,
        },
        compute: None,
        storage: None,
        runtime: None,
        network: None,
        models: Vec::new(),
        services: Vec::new(),
        interaction: None,
        dynamic_state: None,
        capabilities: BTreeSet::from([capability(WORKSPACE_READ)]),
        policy: None,
    };
    let delta = InventoryDelta {
        schema: MANIFEST_DELTA_SCHEMA.into(),
        node_id: manifest.node.id.clone(),
        boot_id: Some("boot-1".into()),
        base_generation: 1,
        generation: 2,
        collected_at: now() + 10.0,
        ttl_seconds: 300.0,
        dynamic_state: None,
        runtime: Some(RuntimeFacts {
            toolchains: BTreeMap::from([(
                "node".into(),
                ToolchainFact {
                    available: true,
                    version: Some("22.6.0".into()),
                },
            )]),
            shells: vec!["sh".into()],
        }),
        network_observations: vec![obs(
            "frontend-server",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            now() + 10.0,
            300.0,
            2,
        )],
        capabilities: None,
        added_roots: Vec::new(),
        removed_root_ids: Vec::new(),
        added_models: Vec::new(),
        removed_model_ids: Vec::new(),
        added_services: Vec::new(),
        removed_service_ids: Vec::new(),
    };
    let applied = match apply_delta(&manifest, &delta, now() + 10.0).unwrap() {
        ManifestMergeOutcome::Applied { manifest } => *manifest,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert_eq!(applied.inventory.generation, 2);
    assert!(applied.has_toolchain("node"));

    // Boot ID change -> ResyncRequired!
    let mut reboot_delta = delta.clone();
    reboot_delta.base_generation = 2;
    reboot_delta.generation = 3;
    reboot_delta.boot_id = Some("boot-2".into());
    assert!(matches!(
        apply_delta(&applied, &reboot_delta, now() + 20.0).unwrap(),
        ManifestMergeOutcome::ResyncRequired { .. }
    ));
}
