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
