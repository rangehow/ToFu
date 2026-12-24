//! ToFu Network Fabric: directed reachability, topology, bidirectional service
//! exports and network placement.

pub mod catalog;
pub mod http_service;
pub mod placement;
pub mod public_page;
pub mod reachability;
#[cfg(target_os = "linux")]
pub mod relay_socket;
pub mod service_exports;
pub mod tcp_service;
pub mod topology;
#[cfg(unix)]
pub mod web_forward;

pub use placement::{
    place_network, NetworkPlacementDecision, NetworkPlacementMode, NetworkPlacementRequest,
};
pub use reachability::{
    classify_http_status, EvidenceSource, NetworkObservation, ReachabilityCell, ReachabilityMatrix,
    ReachabilityMatrixRow, ReachabilityState, ReachabilityTable,
};
pub use service_exports::{
    evaluate_export_permission, settle_task_grants, BridgeKind, DataClassification, DataPolicy,
    NetworkServiceExport, TaskNetworkGrant,
};
pub use topology::NetworkTopology;
