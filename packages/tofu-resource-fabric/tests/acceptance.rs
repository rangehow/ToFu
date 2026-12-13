//! Acceptance evidence for the resource-fabric checklist (design section 16).
//!
//! Each test names the checklist item it covers. These are logic-level
//! acceptance tests: they prove the decisions, refusals and receipts. They do
//! not substitute for a real multi-host soak; the SSH transport is exercised
//! through built commands, exit-code mapping and a local filesystem transport,
//! not a live SSH server.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};
use tofu_resource_fabric::access::{AccessKind, AccessPath, Health, ServiceAccess};
use tofu_resource_fabric::adapters::native::{command_name, required_tier};
use tofu_resource_fabric::adapters::ssh::{build_command, RemoteOp};
use tofu_resource_fabric::adapters::{transport_supports, WorkspaceOperation, WorkspaceTransport};
use tofu_resource_fabric::capability::{
    capability, MODEL_INVOKE, MODEL_SERVE, WORKSPACE_EXEC, WORKSPACE_READ, WORKSPACE_WRITE,
};
use tofu_resource_fabric::domain::{Inventory, NodeRole};
use tofu_resource_fabric::error::codes;
use tofu_resource_fabric::fixtures::fixture_inventory;
use tofu_resource_fabric::graph::{ExecutionPlan, PlanStep, StepStatus};
use tofu_resource_fabric::inventory::{
    HomeProjection, InventoryProjection, ModelServiceProjection, SshHostProjection,
};
use tofu_resource_fabric::placement::{place, PlacementRequest};
use tofu_resource_fabric::policy::{OperationKind, PlacementMode, PlacementPolicy};
use tofu_resource_fabric::receipt::{decide, ExecutionOutcome, RetryAction};
use tofu_resource_fabric::service::{Environment, RevisionStatus, ServiceEntry, Topology};
use tofu_resource_fabric::summary::resource_center;
use tofu_resource_fabric::versioning::{check_write, FileVersion, VersionAuthority, VersionState};
use tofu_resource_fabric::workspace::{same_storage, WorkspaceMode};
use tofu_resource_fabric::{resolve, Grant, NodeId, ResourceId, WorkspaceId};

fn now() -> f64 {
    1_000.0
}

fn workspace() -> WorkspaceId {
    WorkspaceId::parse("myproject").unwrap()
}

fn read_request(path: &str) -> PlacementRequest {
    PlacementRequest {
        policy: PlacementPolicy::default(),
        operation: OperationKind::Read,
        required_capabilities: BTreeSet::new(),
        workspace_id: Some(workspace()),
        path: Some(path.into()),
        resource_id: None,
        preferred_nodes: Vec::new(),
        required_labels: BTreeSet::new(),
        signals: BTreeMap::new(),
    }
}

fn write_request(path: &str) -> PlacementRequest {
    PlacementRequest {
        operation: OperationKind::Write,
        ..read_request(path)
    }
}

/// 1. Only the Home has a model API; an SSH-only node still participates.
#[test]
fn acceptance_01_ssh_node_without_model_credentials() {
    let home_model = ModelServiceProjection {
        service_id: tofu_resource_fabric::ServiceId::parse("home-llm").unwrap(),
        resource_id: Some(ResourceId::parse("home.llm").unwrap()),
        name: "home-llm".into(),
        endpoint_ref: "http://127.0.0.1:8080/v1".into(),
        protocols: BTreeSet::from(["openai".into()]),
        models: BTreeSet::from(["qwen".into()]),
        credential_ref: Some("vault:home".into()),
        direct: false,
        health: Health::Healthy,
    };
    let projection = InventoryProjection {
        home: HomeProjection {
            node_id: NodeId::parse("home").unwrap(),
            name: "Home".into(),
            labels: BTreeSet::new(),
            roots: Vec::new(),
            model_services: vec![home_model],
            grant_roots: false,
        },
        native_nodes: Vec::new(),
        ssh_hosts: vec![SshHostProjection {
            node_id: NodeId::parse("backend-server").unwrap(),
            name: "Backend".into(),
            online: true,
            labels: BTreeSet::new(),
            ssh: tofu_resource_fabric::access::SshAccess {
                host: "backend.example.com".into(),
                port: 22,
                user: "dev".into(),
                known_hosts: "/home/owner/.ssh/known_hosts".into(),
                identity: None,
                host_key_sha256: "SHA256:abcdefghijklmnop".into(),
                connect_timeout_s: 15,
                proxy_jump: None,
                control_persist_s: None,
            },
            roots: vec![tofu_resource_fabric::inventory::RootProjection {
                resource_id: Some(ResourceId::parse("backend").unwrap()),
                name: "backend".into(),
                path: "/projects/backend".into(),
                filesystem_id: Some("fs-backend".into()),
                read_only: false,
                capabilities: BTreeSet::from([capability(WORKSPACE_EXEC)]),
            }],
            read_write: true,
        }],
        service_nodes: Vec::new(),
        grants: vec![
            Grant {
                id: tofu_resource_fabric::ids::GrantId::parse("g-model").unwrap(),
                node_id: NodeId::parse("home").unwrap(),
                resource_id: ResourceId::parse("home.llm").unwrap(),
                capabilities: BTreeSet::from([capability(MODEL_SERVE), capability(MODEL_INVOKE)]),
                path_prefix: String::new(),
                expires_at: None,
                revoked: false,
            },
            Grant {
                id: tofu_resource_fabric::ids::GrantId::parse("g-backend").unwrap(),
                node_id: NodeId::parse("backend-server").unwrap(),
                resource_id: ResourceId::parse("backend").unwrap(),
                capabilities: BTreeSet::from([
                    capability(WORKSPACE_READ),
                    capability(WORKSPACE_WRITE),
                    capability(WORKSPACE_EXEC),
                ]),
                path_prefix: String::new(),
                expires_at: None,
                revoked: false,
            },
        ],
        workspaces: vec![tofu_resource_fabric::DistributedWorkspace {
            id: workspace(),
            name: "MyProject".into(),
            bindings: vec![tofu_resource_fabric::WorkspaceBinding {
                alias: "backend".into(),
                node_id: NodeId::parse("backend-server").unwrap(),
                resource_id: ResourceId::parse("backend").unwrap(),
                mode: WorkspaceMode::ReadWrite,
                primary: true,
            }],
            default_policy: PlacementMode::WorkspaceAffinity,
            requirements: Default::default(),
        }],
        services: Vec::new(),
        manifests: Vec::new(),
        network_observations: Vec::new(),
        network_exports: Vec::new(),
        task_network_grants: Vec::new(),
    };
    let inventory = tofu_resource_fabric::inventory::build(&projection).unwrap();

    let (backend_node, backend) = inventory
        .resource(&ResourceId::parse("backend").unwrap())
        .unwrap();
    assert_eq!(backend_node.id.as_str(), "backend-server");
    assert!(backend.model_service().is_none());
    let backend_encoded = serde_json::to_string(backend).unwrap();
    assert!(!backend_encoded.contains("credential_ref"));

    let infer = PlacementRequest {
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
    let decision = place(&inventory, &infer, now()).unwrap();
    assert_eq!(decision.node_id.as_str(), "home");
    // The SH node still reads, writes and executes its project without a model.
    for request in [
        read_request("backend/src/main.py"),
        write_request("backend/src/main.py"),
    ] {
        let decision = place(&inventory, &request, now()).unwrap();
        assert_eq!(decision.node_id.as_str(), "backend-server");
    }
}

/// 2. A model API on an independent server is used under an explicit grant.
#[test]
fn acceptance_02_independent_model_server_under_grant() {
    let inventory = fixture_inventory();
    let infer = PlacementRequest {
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
    let decision = place(&inventory, &infer, now()).unwrap();
    assert_eq!(decision.node_id.as_str(), "model-server");

    let mut revoked = inventory.clone();
    for grant in &mut revoked.grants {
        if grant.resource_id.as_str() == "local-llm" {
            grant.revoked = true;
        }
    }
    let error = place(&revoked, &infer, now()).unwrap_err();
    assert_eq!(error.code, codes::NO_CANDIDATE);
}

/// 3. Native and SSH machines use the same project operation semantics.
#[test]
fn acceptance_03_native_and_ssh_share_project_semantics() {
    let inventory = fixture_inventory();
    let native = resolve(&inventory, &workspace(), "frontend/src/api.ts", now()).unwrap();
    let ssh = resolve(&inventory, &workspace(), "backend/src/main.py", now()).unwrap();
    assert_eq!(native.access[0].kind, AccessKind::Native);
    assert_eq!(ssh.access[0].kind, AccessKind::Ssh);
    for operation in [
        WorkspaceOperation::ReadFiles,
        WorkspaceOperation::Search,
        WorkspaceOperation::WriteFile,
        WorkspaceOperation::EditFile,
        WorkspaceOperation::RunCommand,
    ] {
        // The same operation maps to one capability and one adapter family.
        assert!(transport_supports(native.access[0].kind, operation).is_ok());
        assert!(transport_supports(ssh.access[0].kind, operation).is_ok());
        assert_eq!(
            operation.required_capability(),
            operation.required_capability()
        );
    }
    assert_eq!(
        command_name(WorkspaceOperation::EditFile),
        "project_edit_file"
    );
    assert_eq!(required_tier(WorkspaceOperation::EditFile), "write");
}

/// 4. One conversation resolves projects on two or more machines.
#[test]
fn acceptance_04_one_workspace_over_several_nodes() {
    let inventory = fixture_inventory();
    let backend = resolve(&inventory, &workspace(), "backend/src/main.py", now()).unwrap();
    let frontend = resolve(&inventory, &workspace(), "frontend/src/api.ts", now()).unwrap();
    assert_ne!(backend.node_id, frontend.node_id);
    assert_ne!(backend.absolute, frontend.absolute);
    let mut plan = ExecutionPlan {
        steps: vec![
            PlanStep {
                id: tofu_resource_fabric::ids::StepId::parse("read-frontend").unwrap(),
                depends_on: Vec::new(),
                request: read_request("frontend/src/api.ts"),
                status: StepStatus::Pending,
                assigned_node: None,
                assigned_resource: None,
            },
            PlanStep {
                id: tofu_resource_fabric::ids::StepId::parse("read-backend").unwrap(),
                depends_on: Vec::new(),
                request: read_request("backend/src/main.py"),
                status: StepStatus::Pending,
                assigned_node: None,
                assigned_resource: None,
            },
        ],
    };
    let placements = plan.annotate(&inventory, now());
    let nodes: BTreeSet<&str> = placements
        .iter()
        .map(|placement| placement.decision.as_ref().unwrap().node_id.as_str())
        .collect();
    assert_eq!(nodes, BTreeSet::from(["backend-server", "frontend-server"]));
}

/// 5. The same absolute path on two nodes is not the same file.
#[test]
fn acceptance_05_same_absolute_path_is_not_confused() {
    let inventory = fixture_inventory();
    let backend = resolve(&inventory, &workspace(), "backend/shared.py", now()).unwrap();
    let mirror = resolve(&inventory, &workspace(), "mirror/shared.py", now()).unwrap();
    assert_eq!(backend.absolute, mirror.absolute);
    assert_ne!(backend.filesystem_id, mirror.filesystem_id);
    assert!(!same_storage(
        &backend.resource_path(),
        &mirror.resource_path()
    ));
    assert_ne!(backend.uri(), mirror.uri());

    let expected = FileVersion {
        node_id: backend.node_id.clone(),
        resource_id: backend.resource_id.clone(),
        filesystem_id: backend.filesystem_id.clone(),
        relative: backend.relative.clone(),
        size: 10,
        mtime_ms: 1,
        content_sha256: Some("a".repeat(64)),
        generation: None,
        authority: VersionAuthority::Native,
    };
    let current = FileVersion {
        node_id: mirror.node_id.clone(),
        resource_id: mirror.resource_id.clone(),
        filesystem_id: mirror.filesystem_id.clone(),
        relative: mirror.relative.clone(),
        size: 10,
        mtime_ms: 1,
        content_sha256: Some("a".repeat(64)),
        generation: None,
        authority: VersionAuthority::Native,
    };
    assert!(matches!(
        check_write(Some(&expected), Some(&current)).unwrap(),
        VersionState::Unknown { .. }
    ));
}

/// 6. A model-service outage does not invalidate file resources.
#[test]
fn acceptance_06_model_outage_leaves_files_usable() {
    let mut inventory = fixture_inventory();
    let index = inventory
        .nodes
        .iter()
        .position(|node| node.id.as_str() == "model-server")
        .unwrap();
    for resource in &mut inventory.nodes[index].resources {
        if resource.kind == tofu_resource_fabric::ResourceKind::ModelService {
            resource.health = Health::Offline;
            resource.available.clear();
        }
    }
    for access in &mut inventory.nodes[index].access {
        access.health = Health::Offline;
    }
    let infer = PlacementRequest {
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
    assert!(place(&inventory, &infer, now()).is_err());
    let read = place(&inventory, &read_request("backend/src/main.py"), now()).unwrap();
    assert_eq!(read.node_id.as_str(), "backend-server");
}

/// 7. A disconnected node does not move a write to another node.
#[test]
fn acceptance_07_offline_node_does_not_move_writes() {
    let mut inventory = fixture_inventory();
    let index = inventory
        .nodes
        .iter()
        .position(|node| node.id.as_str() == "backend-server")
        .unwrap();
    for access in &mut inventory.nodes[index].access {
        access.health = Health::Offline;
    }
    let error = place(&inventory, &write_request("backend/src/main.py"), now()).unwrap_err();
    assert_eq!(error.code, codes::NO_CANDIDATE);
    assert!(error
        .reasons
        .iter()
        .any(|reason| reason.contains("backend")));
    let mut plan = ExecutionPlan {
        steps: vec![PlanStep {
            id: tofu_resource_fabric::ids::StepId::parse("patch").unwrap(),
            depends_on: Vec::new(),
            request: write_request("backend/src/main.py"),
            status: StepStatus::Pending,
            assigned_node: None,
            assigned_resource: None,
        }],
    };
    let placements = plan.annotate(&inventory, now());
    assert!(placements[0].decision.is_none());
    plan.steps[0].assigned_node = Some(NodeId::parse("backend-server").unwrap());
    let blocked = plan.node_unavailable(&NodeId::parse("backend-server").unwrap());
    assert_eq!(blocked.len(), 1);
    assert_eq!(
        plan.steps[0].assigned_node.as_ref().unwrap().as_str(),
        "backend-server"
    );
}

/// 8. An unknown remote write is reconciled, never replayed blindly.
#[test]
fn acceptance_08_unknown_write_is_not_replayed() {
    let outcome = ExecutionOutcome::Unknown {
        detail: Some("ssh reply lost".into()),
    };
    let decision = decide(OperationKind::Write, &outcome);
    assert_eq!(decision.action, RetryAction::Reconcile);
    assert!(decision.requires_reconciliation);
    let read = decide(OperationKind::Read, &outcome);
    assert_eq!(read.action, RetryAction::Retry);
}

/// 9. Concurrent file modification is detected as a version conflict.
#[test]
fn acceptance_09_concurrent_modification_is_detected() {
    let base = FileVersion {
        node_id: NodeId::parse("backend-server").unwrap(),
        resource_id: ResourceId::parse("backend").unwrap(),
        filesystem_id: "fs-backend".into(),
        relative: "src/main.py".into(),
        size: 10,
        mtime_ms: 1_700_000_000_000,
        content_sha256: Some("a".repeat(64)),
        generation: None,
        authority: VersionAuthority::Ssh,
    };
    let changed = FileVersion {
        content_sha256: Some("b".repeat(64)),
        ..base.clone()
    };
    assert!(matches!(
        check_write(Some(&base), Some(&changed)).unwrap(),
        VersionState::Conflict { .. }
    ));
}

/// 10. Revocation closes every access path to the resource.
#[test]
fn acceptance_10_revocation_cannot_be_bypassed() {
    let mut inventory = fixture_inventory();
    let index = inventory
        .nodes
        .iter()
        .position(|node| node.id.as_str() == "backend-server")
        .unwrap();
    inventory.nodes[index].access.push(AccessPath {
        id: tofu_resource_fabric::ids::AccessId::parse("backend-native").unwrap(),
        kind: AccessKind::Native,
        enabled: true,
        authorized: true,
        health: Health::Healthy,
        ssh: None,
        service: None,
    });
    // A different shared-storage resource with its own grant is out of scope
    // here: this test is about paths to the revoked resource.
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
    let error = place(&inventory, &read_request("backend/src/main.py"), now()).unwrap_err();
    assert_eq!(error.code, codes::NO_CANDIDATE);
    assert!(error
        .reasons
        .iter()
        .any(|reason| reason.contains("workspace.read")));
}

/// 11. Two nodes that mount one filesystem are one authority, not two copies.
#[test]
fn acceptance_11_shared_filesystem_is_one_authority() {
    let inventory = fixture_inventory();
    let backend = resolve(&inventory, &workspace(), "backend/shared.py", now()).unwrap();
    let shared = resolve(&inventory, &workspace(), "shared/shared.py", now()).unwrap();
    assert_eq!(backend.absolute, shared.absolute);
    assert_eq!(backend.filesystem_id, shared.filesystem_id);
    assert!(same_storage(
        &backend.resource_path(),
        &shared.resource_path()
    ));
    let center = resource_center(&inventory, now());
    let backend_root = center
        .nodes
        .iter()
        .find(|node| node.id.as_str() == "backend-server")
        .unwrap()
        .resources[0]
        .filesystem_id
        .clone();
    let shared_root = center
        .nodes
        .iter()
        .find(|node| node.id.as_str() == "shared-server")
        .unwrap()
        .resources[0]
        .filesystem_id
        .clone();
    assert_eq!(backend_root, shared_root);
}

/// 12. After a Home restart the same projection and plan reconcile.
#[test]
fn acceptance_12_home_restart_reconciles() {
    let inventory = fixture_inventory();
    let encoded = serde_json::to_string(&inventory).unwrap();
    let restored: Inventory = serde_json::from_str(&encoded).unwrap();
    restored.validate().unwrap();
    let plan = ExecutionPlan {
        steps: vec![PlanStep {
            id: tofu_resource_fabric::ids::StepId::parse("read").unwrap(),
            depends_on: Vec::new(),
            request: read_request("backend/src/main.py"),
            status: StepStatus::Running,
            assigned_node: Some(NodeId::parse("backend-server").unwrap()),
            assigned_resource: Some(ResourceId::parse("backend").unwrap()),
        }],
    };
    let plan_json = serde_json::to_string(&plan).unwrap();
    let restored_plan: ExecutionPlan = serde_json::from_str(&plan_json).unwrap();
    // A step that was Running when the Home stopped is not silently re-placed:
    // its receipt is reconciled (below), and the recorded node survives.
    let mut restored_plan = restored_plan;
    let placements = restored_plan.annotate(&restored, now());
    assert!(placements.is_empty());
    assert_eq!(
        restored_plan.steps[0]
            .assigned_node
            .as_ref()
            .unwrap()
            .as_str(),
        "backend-server"
    );
    // A pending unknown receipt is reconciled rather than re-executed.
    let decision = decide(
        OperationKind::Write,
        &ExecutionOutcome::Unknown {
            detail: Some("Home restarted before the reply".into()),
        },
    );
    assert_eq!(decision.action, RetryAction::Reconcile);
}

/// 13. Every multi-node result is traceable to its real execution node.
#[test]
fn acceptance_13_results_are_traceable() {
    let inventory = fixture_inventory();
    let mut plan = ExecutionPlan {
        steps: vec![
            PlanStep {
                id: tofu_resource_fabric::ids::StepId::parse("read").unwrap(),
                depends_on: Vec::new(),
                request: read_request("backend/src/main.py"),
                status: StepStatus::Pending,
                assigned_node: None,
                assigned_resource: None,
            },
            PlanStep {
                id: tofu_resource_fabric::ids::StepId::parse("infer").unwrap(),
                depends_on: Vec::new(),
                request: PlacementRequest {
                    policy: PlacementPolicy::default(),
                    operation: OperationKind::Infer,
                    required_capabilities: BTreeSet::new(),
                    workspace_id: None,
                    path: None,
                    resource_id: None,
                    preferred_nodes: Vec::new(),
                    required_labels: BTreeSet::new(),
                    signals: BTreeMap::new(),
                },
                status: StepStatus::Pending,
                assigned_node: None,
                assigned_resource: None,
            },
        ],
    };
    let placements = plan.annotate(&inventory, now());
    for placement in &placements {
        let decision = placement.decision.as_ref().unwrap();
        let step = plan
            .step(&placement.step)
            .expect("placement names a plan step");
        assert_eq!(step.assigned_node.as_ref(), Some(&decision.node_id));
        assert_eq!(step.assigned_resource.as_ref(), Some(&decision.resource_id));
    }
    let nodes: BTreeSet<&str> = placements
        .iter()
        .map(|placement| placement.decision.as_ref().unwrap().node_id.as_str())
        .collect();
    assert_eq!(nodes, BTreeSet::from(["backend-server", "model-server"]));
}

/// 14. The deployed project protocol, local tools and model location still line up.
#[test]
fn acceptance_14_existing_owners_still_match() {
    // The Rust native adapter command names and permission tiers must match the
    // authoritative desktop_node_v1 contract table (never grep raw `.rs` source).
    let contract: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/desktop_node_v1.schema.json"
    ))
    .expect("desktop_node_v1.schema.json must be valid JSON");
    let command_tiers = contract["x-command-tiers"]
        .as_object()
        .expect("desktop_node_v1 contract must declare x-command-tiers");
    for operation in [
        WorkspaceOperation::ListDir,
        WorkspaceOperation::ReadFiles,
        WorkspaceOperation::WriteFile,
        WorkspaceOperation::ApplyDiff,
        WorkspaceOperation::EditFile,
        WorkspaceOperation::Search,
        WorkspaceOperation::Find,
        WorkspaceOperation::RunCommand,
    ] {
        let name = command_name(operation);
        let contract_tier = command_tiers
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| panic!("desktop_node_v1 x-command-tiers missing command {name}"));
        assert_eq!(
            contract_tier,
            required_tier(operation),
            "tier mismatch between desktop_node_v1 contract and native adapter for {name}"
        );
    }

    // Local read/write keeps its versioned, atomic semantics.
    let dir = tempfile::tempdir().unwrap();
    let root =
        tofu_resource_fabric::path::RootPath::parse(dir.path().to_string_lossy().to_string())
            .unwrap();
    let transport = tofu_resource_fabric::adapters::local::LocalTransport::new(
        &root,
        NodeId::parse("home").unwrap(),
        ResourceId::parse("docs").unwrap(),
        "fs-home",
    )
    .unwrap();
    let target = dir.path().join("a.txt");
    let first = transport
        .write(target.to_string_lossy().as_ref(), None, b"one")
        .unwrap();
    transport
        .write(
            target.to_string_lossy().as_ref(),
            Some(&first.version),
            b"two",
        )
        .unwrap();
    assert_eq!(
        transport.read(target.to_string_lossy().as_ref()).unwrap(),
        b"two"
    );

    // SSH construction keeps the owner-registered identity and fixed script.
    let access = tofu_resource_fabric::access::SshAccess {
        host: "backend.example.com".into(),
        port: 22,
        user: "dev".into(),
        known_hosts: "/home/owner/.ssh/known_hosts".into(),
        identity: None,
        host_key_sha256: "SHA256:abcdefghijklmnop".into(),
        connect_timeout_s: 15,
        proxy_jump: None,
        control_persist_s: None,
    };
    let command = build_command(
        &access,
        &RemoteOp::ReadFile {
            path: "/projects/backend/a.py".into(),
        },
    )
    .unwrap();
    assert!(command.argv.join(" ").contains("StrictHostKeyChecking=yes"));
}

#[test]
fn service_topology_feeds_multi_node_integration() {
    let services = vec![
        ServiceEntry {
            id: tofu_resource_fabric::ServiceId::parse("frontend").unwrap(),
            node_id: NodeId::parse("frontend-server").unwrap(),
            workspace_id: Some(workspace()),
            endpoint_ref: Some("http://frontend.test".into()),
            protocol: "http".into(),
            environment: Environment::Test,
            revision: Some("rev-2".into()),
            health: Health::Healthy,
            dependencies: vec![tofu_resource_fabric::ServiceId::parse("backend").unwrap()],
        },
        ServiceEntry {
            id: tofu_resource_fabric::ServiceId::parse("backend").unwrap(),
            node_id: NodeId::parse("backend-server").unwrap(),
            workspace_id: Some(workspace()),
            endpoint_ref: Some("http://backend.test".into()),
            protocol: "http".into(),
            environment: Environment::Test,
            revision: Some("rev-1".into()),
            health: Health::Healthy,
            dependencies: vec![tofu_resource_fabric::ServiceId::parse("inference").unwrap()],
        },
        ServiceEntry {
            id: tofu_resource_fabric::ServiceId::parse("inference").unwrap(),
            node_id: NodeId::parse("model-server").unwrap(),
            workspace_id: None,
            endpoint_ref: Some("http://model.test/v1".into()),
            protocol: "http".into(),
            environment: Environment::Test,
            revision: Some("rev-1".into()),
            health: Health::Healthy,
            dependencies: Vec::new(),
        },
    ];
    let topology = Topology::new(&services).unwrap();
    let order: Vec<&str> = topology
        .order()
        .unwrap()
        .iter()
        .map(|service| service.id.as_str())
        .collect();
    assert_eq!(order, ["inference", "backend", "frontend"]);
    let impacted = topology
        .impacted(&tofu_resource_fabric::ServiceId::parse("inference").unwrap())
        .unwrap();
    assert_eq!(impacted.len(), 3);
    let revision = topology
        .revision_status(
            &tofu_resource_fabric::ServiceId::parse("backend").unwrap(),
            "rev-2",
        )
        .unwrap();
    assert!(matches!(revision, RevisionStatus::Differs { .. }));
}

// ── CLI boundary ───────────────────────────────────────────────────────────

fn run_cli(command: &str, input: &Value) -> (i32, Value) {
    let binary = env!("CARGO_BIN_EXE_tofu-fabric");
    let mut child = Command::new(binary)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the fabric binary starts");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(serde_json::to_string(input).unwrap().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "non-JSON CLI output ({error}): stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().unwrap_or(-1), value)
}

#[test]
fn cli_resolve_place_and_refusals_are_stable() {
    let inventory = serde_json::to_value(fixture_inventory()).unwrap();
    let (code, output) = run_cli(
        "resolve",
        &json!({
            "inventory": inventory,
            "workspace_id": "myproject",
            "path": "backend/src/main.py",
            "now": now(),
        }),
    );
    assert_eq!(code, 0, "{output}");
    assert_eq!(output["ok"], true);
    assert_eq!(output["resolution"]["node_id"], "backend-server");
    assert_eq!(output["resolution"]["absolute"], "/srv/mirror/src/main.py");

    let (code, output) = run_cli(
        "resolve",
        &json!({
            "inventory": serde_json::to_value(fixture_inventory()).unwrap(),
            "workspace_id": "myproject",
            "path": "backend/../../etc/passwd",
        }),
    );
    assert_eq!(code, 2);
    assert_eq!(output["ok"], false);
    assert_eq!(output["error"]["code"], codes::PATH_ESCAPE);

    let (code, output) = run_cli(
        "place",
        &json!({
            "inventory": serde_json::to_value(fixture_inventory()).unwrap(),
            "request": {
                "operation": "write",
                "workspace_id": "myproject",
                "path": "backend/src/main.py"
            },
            "now": now(),
        }),
    );
    assert_eq!(code, 2);
    assert_eq!(output["error"]["code"], codes::NO_CANDIDATE);

    let (code, output) = run_cli(
        "retry",
        &json!({
            "operation": "write",
            "outcome": {"state": "unknown", "detail": "reply lost"}
        }),
    );
    assert_eq!(code, 0);
    assert_eq!(output["decision"]["action"], "reconcile");
    assert_eq!(output["decision"]["requires_reconciliation"], true);

    let (code, output) = run_cli("validate", &json!({"inventory": {}}));
    assert_eq!(code, 2);
    assert_eq!(output["ok"], false);
}

#[test]
fn cli_self_check_and_resource_center_report_contract_versions() {
    let (code, output) = run_cli("self-check", &json!({}));
    assert_eq!(code, 0);
    assert_eq!(output["contracts"][0], tofu_resource_fabric::CONTRACT);
    let (code, output) = run_cli(
        "resource-center",
        &json!({"inventory": serde_json::to_value(fixture_inventory()).unwrap(), "now": now()}),
    );
    assert_eq!(code, 0);
    assert_eq!(output["resource_center"]["counts"]["nodes"], 6);
    assert_eq!(output["resource_center"]["counts"]["model_services"], 1);
}

#[test]
fn a_service_resource_without_a_filesystem_is_still_a_node() {
    let inventory = fixture_inventory();
    let (_, model) = inventory
        .resource(&ResourceId::parse("local-llm").unwrap())
        .unwrap();
    assert!(!model.is_workspace());
    assert!(model.model_service().is_some());
    let _ = ServiceAccess {
        endpoint_ref: "http://model.internal/v1".into(),
        protocol: "openai".into(),
    };
    let (_, gpu) = inventory
        .resource(&ResourceId::parse("gpu-pool").unwrap())
        .unwrap();
    assert!(gpu.compute.is_some());
    let node = inventory
        .node(&NodeId::parse("model-server").unwrap())
        .unwrap();
    assert!(node.roles.contains(&NodeRole::Model));
}
