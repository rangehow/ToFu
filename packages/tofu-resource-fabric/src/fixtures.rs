//! Fixture inventory used by the crate tests and the contract guards.
//!
//! It is deliberately small but exercises every access kind, a shared
//! filesystem, two nodes with the same absolute path, a model-only service and
//! an explicitly read-only grant. It is example data, not a product default.

use crate::access::{AccessKind, AccessPath, Health, ServiceAccess, SshAccess};
use crate::capability::{
    COMPUTE_GPU, MODEL_INVOKE, MODEL_SERVE, WORKSPACE_ADVERTISE, WORKSPACE_EXEC, WORKSPACE_GUI,
    WORKSPACE_READ, WORKSPACE_SEARCH, WORKSPACE_STREAM, WORKSPACE_TEST, WORKSPACE_TRACE,
    WORKSPACE_WRITE,
};
use crate::domain::{
    ComputeResource, DefaultAccess, Grant, HomeRecord, Inventory, ModelService, Node, NodePolicy,
    NodeRole, Resource, ResourceKind, WorkspaceRoot, WorkspaceScope,
};
use crate::ids::{AccessId, GrantId, NodeId, ResourceId, ServiceId, WorkspaceId};
use crate::path::RootPath;
use crate::workspace::{DistributedWorkspace, WorkspaceBinding, WorkspaceMode};
use std::collections::BTreeSet;

pub fn now() -> f64 {
    1_000.0
}

fn cap(name: &str) -> crate::capability::Capability {
    crate::capability::capability(name)
}

fn caps(names: &[&str]) -> BTreeSet<crate::capability::Capability> {
    names.iter().map(|name| cap(name)).collect()
}

fn access(id: &str, kind: AccessKind) -> AccessPath {
    AccessPath {
        id: AccessId::parse(id).unwrap(),
        kind,
        enabled: true,
        authorized: true,
        health: Health::Healthy,
        ssh: None,
        service: None,
    }
}

fn ssh_access(id: &str) -> AccessPath {
    AccessPath {
        id: AccessId::parse(id).unwrap(),
        kind: AccessKind::Ssh,
        enabled: true,
        authorized: true,
        health: Health::Healthy,
        ssh: Some(SshAccess {
            host: "backend.example.com".into(),
            port: 22,
            user: "dev".into(),
            known_hosts: "/home/owner/.ssh/known_hosts".into(),
            identity: None,
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            connect_timeout_s: 15,
            proxy_jump: None,
            control_persist_s: None,
        }),
        service: None,
    }
}

fn service_access(id: &str, endpoint: &str) -> AccessPath {
    AccessPath {
        id: AccessId::parse(id).unwrap(),
        kind: AccessKind::Service,
        enabled: true,
        authorized: true,
        health: Health::Healthy,
        ssh: None,
        service: Some(ServiceAccess {
            endpoint_ref: endpoint.into(),
            protocol: "openai".into(),
        }),
    }
}

fn workspace(
    node: &str,
    id: &str,
    name: &str,
    root: &str,
    filesystem: &str,
    read_only: bool,
    declared: BTreeSet<crate::capability::Capability>,
) -> Resource {
    Resource {
        id: ResourceId::parse(id).unwrap(),
        node_id: NodeId::parse(node).unwrap(),
        kind: ResourceKind::Workspace,
        name: name.into(),
        declared: declared.clone(),
        available: declared,
        health: Health::Healthy,
        workspace: Some(WorkspaceRoot {
            root: RootPath::parse(root).unwrap(),
            filesystem_id: filesystem.into(),
            read_only,
        }),
        model_service: None,
        compute: None,
        service: None,
        browser: None,
    }
}

fn grant(
    id: &str,
    node: &str,
    resource: &str,
    capabilities: BTreeSet<crate::capability::Capability>,
) -> Grant {
    Grant {
        id: GrantId::parse(id).unwrap(),
        node_id: NodeId::parse(node).unwrap(),
        resource_id: ResourceId::parse(resource).unwrap(),
        capabilities,
        path_prefix: String::new(),
        expires_at: None,
        revoked: false,
    }
}

pub fn fixture_inventory() -> Inventory {
    let home = Node {
        id: NodeId::parse("home").unwrap(),
        name: "ToFu Home".into(),
        labels: BTreeSet::from(["control".to_string()]),
        roles: BTreeSet::from([
            NodeRole::Home,
            NodeRole::Control,
            NodeRole::Execution,
            NodeRole::Storage,
        ]),
        access: vec![access("home-local", AccessKind::Local)],
        resources: vec![workspace(
            "home",
            "docs",
            "docs",
            "/srv/docs",
            "fs-home",
            false,
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_WRITE,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
                WORKSPACE_STREAM,
                WORKSPACE_TRACE,
                WORKSPACE_ADVERTISE,
            ]),
        )],
        policy: NodePolicy {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: DefaultAccess::ReadWrite,
        },
    };

    let backend = Node {
        id: NodeId::parse("backend-server").unwrap(),
        name: "Backend Server".into(),
        labels: BTreeSet::from(["linux".to_string(), "python".to_string()]),
        roles: BTreeSet::from([NodeRole::Execution, NodeRole::Storage]),
        access: vec![ssh_access("backend-ssh")],
        resources: vec![workspace(
            "backend-server",
            "backend",
            "backend",
            "/srv/mirror",
            "fs-backend",
            false,
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_WRITE,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
                WORKSPACE_STREAM,
                WORKSPACE_TRACE,
            ]),
        )],
        policy: NodePolicy {
            workspace_scope: WorkspaceScope::RegisteredRoots,
            default_access: DefaultAccess::ReadOnly,
        },
    };

    let frontend = Node {
        id: NodeId::parse("frontend-server").unwrap(),
        name: "Frontend Server".into(),
        labels: BTreeSet::from(["linux".to_string(), "node".to_string()]),
        roles: BTreeSet::from([NodeRole::Execution, NodeRole::Storage]),
        access: vec![access("frontend-native", AccessKind::Native)],
        resources: vec![workspace(
            "frontend-server",
            "frontend",
            "frontend",
            "/srv/frontend",
            "fs-frontend",
            false,
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_WRITE,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
                WORKSPACE_STREAM,
                WORKSPACE_TRACE,
                WORKSPACE_GUI,
                WORKSPACE_ADVERTISE,
            ]),
        )],
        policy: NodePolicy::default(),
    };

    let mirror = Node {
        id: NodeId::parse("mirror-server").unwrap(),
        name: "Mirror Server".into(),
        labels: BTreeSet::new(),
        roles: BTreeSet::from([NodeRole::Execution, NodeRole::Storage]),
        access: vec![access("mirror-native", AccessKind::Native)],
        resources: vec![workspace(
            "mirror-server",
            "mirror",
            "mirror",
            "/srv/mirror",
            "fs-mirror",
            false,
            caps(&[WORKSPACE_READ, WORKSPACE_SEARCH]),
        )],
        policy: NodePolicy::default(),
    };

    let shared = Node {
        id: NodeId::parse("shared-server").unwrap(),
        name: "Shared Storage Server".into(),
        labels: BTreeSet::new(),
        roles: BTreeSet::from([NodeRole::Execution, NodeRole::Storage]),
        access: vec![access("shared-native", AccessKind::Native)],
        resources: vec![workspace(
            "shared-server",
            "shared",
            "shared",
            "/srv/mirror",
            "fs-backend",
            false,
            caps(&[WORKSPACE_READ, WORKSPACE_SEARCH]),
        )],
        policy: NodePolicy::default(),
    };

    let model = Node {
        id: NodeId::parse("model-server").unwrap(),
        name: "Model Server".into(),
        labels: BTreeSet::from(["gpu".to_string()]),
        roles: BTreeSet::from([NodeRole::Model, NodeRole::Service]),
        access: vec![
            access("model-native", AccessKind::Native),
            service_access("model-service", "http://model.internal/v1"),
        ],
        resources: vec![
            Resource {
                id: ResourceId::parse("local-llm").unwrap(),
                node_id: NodeId::parse("model-server").unwrap(),
                kind: ResourceKind::ModelService,
                name: "local-llm".into(),
                declared: caps(&[MODEL_SERVE, MODEL_INVOKE]),
                available: caps(&[MODEL_SERVE, MODEL_INVOKE]),
                health: Health::Healthy,
                workspace: None,
                model_service: Some(ModelService {
                    service_id: ServiceId::parse("local-llm").unwrap(),
                    endpoint_ref: "http://model.internal/v1".into(),
                    protocols: BTreeSet::from(["openai".to_string()]),
                    models: BTreeSet::from(["qwen".to_string()]),
                    credential_ref: Some("vault:model-server".into()),
                }),
                compute: None,
                service: None,
                browser: None,
            },
            Resource {
                id: ResourceId::parse("gpu-pool").unwrap(),
                node_id: NodeId::parse("model-server").unwrap(),
                kind: ResourceKind::Compute,
                name: "gpu-pool".into(),
                declared: caps(&[COMPUTE_GPU]),
                available: caps(&[COMPUTE_GPU]),
                health: Health::Healthy,
                workspace: None,
                model_service: None,
                compute: Some(ComputeResource {
                    accelerators: BTreeSet::from(["cuda".to_string()]),
                    labels: BTreeSet::new(),
                }),
                service: None,
                browser: None,
            },
        ],
        policy: NodePolicy::default(),
    };

    let grants = vec![
        grant(
            "grant-home-docs",
            "home",
            "docs",
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_WRITE,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
                WORKSPACE_STREAM,
                WORKSPACE_TRACE,
            ]),
        ),
        grant(
            "grant-backend",
            "backend-server",
            "backend",
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
            ]),
        ),
        grant(
            "grant-frontend",
            "frontend-server",
            "frontend",
            caps(&[
                WORKSPACE_READ,
                WORKSPACE_SEARCH,
                WORKSPACE_WRITE,
                WORKSPACE_EXEC,
                WORKSPACE_TEST,
                WORKSPACE_STREAM,
                WORKSPACE_TRACE,
                WORKSPACE_GUI,
            ]),
        ),
        grant(
            "grant-mirror",
            "mirror-server",
            "mirror",
            caps(&[WORKSPACE_READ, WORKSPACE_SEARCH]),
        ),
        grant(
            "grant-shared",
            "shared-server",
            "shared",
            caps(&[WORKSPACE_READ, WORKSPACE_SEARCH]),
        ),
        grant(
            "grant-model",
            "model-server",
            "local-llm",
            caps(&[MODEL_SERVE, MODEL_INVOKE]),
        ),
    ];

    let myproject = DistributedWorkspace {
        id: WorkspaceId::parse("myproject").unwrap(),
        name: "MyProject".into(),
        bindings: vec![
            WorkspaceBinding {
                alias: "backend".into(),
                node_id: NodeId::parse("backend-server").unwrap(),
                resource_id: ResourceId::parse("backend").unwrap(),
                mode: WorkspaceMode::ReadWrite,
                primary: false,
            },
            WorkspaceBinding {
                alias: "frontend".into(),
                node_id: NodeId::parse("frontend-server").unwrap(),
                resource_id: ResourceId::parse("frontend").unwrap(),
                mode: WorkspaceMode::ReadWrite,
                primary: false,
            },
            WorkspaceBinding {
                alias: "mirror".into(),
                node_id: NodeId::parse("mirror-server").unwrap(),
                resource_id: ResourceId::parse("mirror").unwrap(),
                mode: WorkspaceMode::ReadOnly,
                primary: false,
            },
            WorkspaceBinding {
                alias: "shared".into(),
                node_id: NodeId::parse("shared-server").unwrap(),
                resource_id: ResourceId::parse("shared").unwrap(),
                mode: WorkspaceMode::ReadOnly,
                primary: false,
            },
        ],
        default_policy: Default::default(),
        requirements: Default::default(),
    };

    let docs = DistributedWorkspace {
        id: WorkspaceId::parse("docs").unwrap(),
        name: "Documentation".into(),
        bindings: vec![WorkspaceBinding {
            alias: "docs".into(),
            node_id: NodeId::parse("home").unwrap(),
            resource_id: ResourceId::parse("docs").unwrap(),
            mode: WorkspaceMode::ReadWrite,
            primary: true,
        }],
        default_policy: Default::default(),
        requirements: Default::default(),
    };

    Inventory {
        home: HomeRecord {
            node_id: NodeId::parse("home").unwrap(),
            name: "ToFu Home".into(),
        },
        nodes: vec![home, backend, frontend, mirror, shared, model],
        grants,
        workspaces: vec![myproject, docs],
        services: Vec::new(),
        manifests: Vec::new(),
        network_observations: Vec::new(),
        network_exports: Vec::new(),
        task_network_grants: Vec::new(),
    }
}
