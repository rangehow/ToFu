//! ToFu Resource Fabric: the owner of cross-node resource inventory,
//! workspace resolution, placement, service topology and execution receipts.
//!
//! Boundaries (see `docs/modules/resource_fabric.md`):
//!
//! - **Identity, pairing, model registration and task lifecycle keep their
//!   existing owners.** This crate consumes their read models through
//!   `inventory::InventoryProjection`; the resulting `Inventory` is an
//!   ephemeral snapshot, never a second registry.
//! - **The Agent keeps one set of project tools.** `adapters` maps the same
//!   operation to Local, Native, SSH or Service; it does not add
//!   `ssh_read_file`-style siblings.
//! - **Placement is deterministic.** Hard constraints (identity, workspace,
//!   grants, capabilities, access, labels, health) precede scoring. A write or
//!   environment-bound execution is never relocated to another node.
//! - **Unknown is not failure.** `receipt` distinguishes not-sent, executed-
//!   then-failed and unknown, so a remote write is reconciled, not replayed.
//!
//! The JSON boundary (`tofu-fabric`) exposes these decisions to the Home's
//! Python glue. That glue projects existing stores and performs transport; it
//! does not reimplement a decision made here.

pub mod access;
pub mod adapters;
pub mod capability;
pub mod changes;
pub mod cloud_drive;
pub mod colab;
pub mod colab_execution;
pub mod command_services;
pub mod discovery;
pub mod domain;
pub mod error;
pub mod fixtures;
pub mod gdrive;
pub mod graph;
pub mod hub;
pub mod ids;
pub mod inventory;
pub mod joint_placement;
pub mod migration;
pub mod model_cutover;
pub mod mount_confinement;
pub mod native_workspace;
pub mod network;
pub mod observations;
pub mod oci_service;
pub mod path;
pub mod placement;
pub mod placement_advice;
pub mod policy;
pub mod receipt;
pub mod registered;
pub mod remote_access;
pub mod resource_graph;
pub mod service;
pub mod service_cutover;
pub mod summary;
pub mod supply;
pub mod toolchain_discovery;
pub mod versioning;
pub mod workspace;
pub mod workspace_directory;
pub mod workspace_execution;
pub mod workspace_file;
pub mod workspace_mutation;

#[cfg(test)]
mod test_support;

pub use access::{AccessKind, AccessPath, Health};
pub use capability::{
    BidirectionalPermission, Capability, ResourceCapabilityReport, ResourceDimension,
};
pub use discovery::{
    apply_delta, InventoryDelta, ManifestMergeOutcome, NodeManifest, ProtocolFeatures,
    ProtocolNegotiation, MANIFEST_DELTA_SCHEMA, MANIFEST_SCHEMA,
};
pub use domain::{Grant, HomeRecord, Inventory, Node, Resource, ResourceKind};
pub use error::{FabricError, Result};
pub use ids::{NodeId, ResourceId, ServiceId, WorkspaceId};
pub use joint_placement::{
    place_joint, JointPlacementDecision, JointPlacementRequest, ModelResidencyConstraint,
};
pub use network::{
    classify_http_status, evaluate_export_permission, place_network, settle_task_grants,
    BridgeKind, DataClassification, DataPolicy, EvidenceSource, NetworkObservation,
    NetworkPlacementDecision, NetworkPlacementMode, NetworkPlacementRequest, NetworkServiceExport,
    NetworkTopology, ReachabilityCell, ReachabilityMatrix, ReachabilityState, ReachabilityTable,
    TaskNetworkGrant,
};
pub use placement::{place, PlacementDecision, PlacementRequest, PlacementSignals};
pub use policy::{OperationKind, PlacementMode, PlacementPolicy};
pub use receipt::{ExecutionOutcome, ExecutionReceipt, RetryAction, RetryDecision};
pub use resource_graph::{
    EdgeKind, EntityKind, GraphEdge, GraphEntity, ResourceGraph, RESOURCE_GRAPH_SCHEMA,
};
pub use summary::{resource_center, ResourceCenter};
pub use versioning::{check_write, FileVersion, VersionState};
pub use workspace::{resolve, resolve_uri, DistributedWorkspace, ResolvedPath, WorkspaceBinding};

/// Contract identity this crate implements.
pub const CONTRACT: &str = "tofu.resource-fabric/v1";
pub const WORKSPACE_CONTRACT: &str = "tofu.distributed-workspace/v1";
pub const SERVICE_CONTRACT: &str = "tofu.service-resource/v1";
pub const MANIFEST_CONTRACT: &str = "tofu.node-manifest/v1";
pub const RESOURCE_GRAPH_CONTRACT: &str = "tofu.resource-graph/v1";
pub const CAPABILITY_CONTRACT: &str = "tofu.resource-capability/v1";
pub const NETWORK_OBSERVATION_CONTRACT: &str = "tofu.network-observation/v1";
pub const NETWORK_EXPORT_CONTRACT: &str = "tofu.network-service-export/v1";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
