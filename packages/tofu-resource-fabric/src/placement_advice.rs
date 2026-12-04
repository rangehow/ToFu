//! Ask the existing Resource Fabric planners for compact, read-only advice.
use crate::{
    error::{codes, FabricError, Result},
    joint_placement::{place_joint, JointPlacementRequest},
    network::{place_network, service_exports::DataClassification, NetworkPlacementRequest},
    placement::{PlacementDecision, PlacementRequest},
    policy::{OperationKind, PlacementPolicy},
    Inventory, ResourceId, ServiceId, WorkspaceId,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn schema() -> Value {
    json!({
        "type":"object",
        "description":"Plan where requested resources can be used. Returns stable IDs without running anything.",
        "properties":{
            "workspace_id":{"type":"string","description":"The registered workspace ID."},
            "path":{"type":"string","description":"The workspace-relative logical path when a binding must be selected."},
            "execute":{"type":"boolean","description":"Check where the selected workspace permits a command."},
            "runtimes":{"type":"array","items":{"type":"string"},"description":"Toolchains the execution node must already have, e.g. cargo."},
            "model_resource_id":{"type":"string","description":"Optional registered model service resource."},
            "service_id":{"type":"string","description":"Optional registered dependency service."},
            "network":{"type":"object","description":"Optional exact target from registered, observed network evidence.","properties":{
                "target":{"type":"string"},"protocol":{"type":"string"}
            },"required":["target","protocol"],"additionalProperties":false}
        },
        "additionalProperties":false
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    workspace_id: Option<WorkspaceId>,
    path: Option<String>,
    #[serde(default)]
    execute: bool,
    #[serde(default)]
    runtimes: std::collections::BTreeSet<String>,
    model_resource_id: Option<ResourceId>,
    service_id: Option<ServiceId>,
    network: Option<Network>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Network {
    target: String,
    protocol: String,
}

fn placement(
    operation: OperationKind,
    workspace_id: Option<WorkspaceId>,
    path: Option<String>,
    resource_id: Option<ResourceId>,
) -> PlacementRequest {
    PlacementRequest {
        operation,
        policy: PlacementPolicy::default(),
        workspace_id,
        path,
        resource_id,
        required_capabilities: Default::default(),
        preferred_nodes: Vec::new(),
        required_labels: Default::default(),
        signals: Default::default(),
    }
}

fn destination(decision: PlacementDecision) -> Value {
    json!({
        "node": decision.node_id,
        "resource": decision.resource_id,
        "transport": decision.access.kind,
    })
}

fn advise(inventory: &Inventory, request: Request, now: f64) -> Result<Value> {
    if (request.execute || request.path.is_some()) && request.workspace_id.is_none() {
        return Err(FabricError::new(
            codes::INVALID,
            "Select a registered workspace first.",
        ));
    }
    if !request.runtimes.is_empty() && !request.execute {
        return Err(FabricError::new(
            codes::INVALID,
            "Runtime requirements need an execution request.",
        ));
    }
    if request.workspace_id.is_none()
        && request.model_resource_id.is_none()
        && request.service_id.is_none()
        && request.network.is_none()
    {
        return Err(FabricError::new(
            codes::INVALID,
            "Choose a workspace, model, service, or observed network target.",
        ));
    }

    let workspace = |operation| {
        placement(
            operation,
            request.workspace_id.clone(),
            request.path.clone(),
            None,
        )
    };
    let plan = place_joint(
        inventory,
        &JointPlacementRequest {
            storage: request
                .workspace_id
                .as_ref()
                .map(|_| workspace(OperationKind::Read)),
            execution: request.execute.then(|| workspace(OperationKind::Execute)),
            required_runtimes: request.runtimes,
            model: request
                .model_resource_id
                .map(|id| placement(OperationKind::Infer, None, None, Some(id))),
            model_residency: None,
            network: None,
            service_id: request.service_id,
        },
        now,
    )?;

    let mut output = json!({"evidence": "authorized_resource_placement"});
    if let Some(network) = request.network {
        let consumer = plan
            .execution
            .as_ref()
            .or(plan.storage.as_ref())
            .map(|placement| &placement.node_id)
            .unwrap_or(&inventory.home.node_id);
        let path = place_network(
            inventory,
            &NetworkPlacementRequest {
                consumer_node_id: consumer.clone(),
                target: network.target,
                protocol: network.protocol,
                data_classification: DataClassification::Restricted,
                home_id: None,
                task_id: None,
                task_scope: None,
                configured_proxy_available: false,
                requires_source_egress: false,
                preferred_provider_nodes: Vec::new(),
                excluded_provider_nodes: Default::default(),
            },
            now,
        )?;
        output["network"] = json!({
            "mode": path.mode,
            "provider": path.provider_node_id,
            "target": path.target,
        });
    }
    for (key, decision) in [
        ("storage", plan.storage),
        ("execution", plan.execution),
        ("model", plan.model),
    ] {
        if let Some(decision) = decision {
            output[key] = destination(decision);
        }
    }
    if let Some(service) = plan.service {
        output["service"] = json!({"id": service.service_id, "node": service.node_id});
    }
    Ok(output)
}

pub fn report(inventory: &Inventory, input: &Value, now: f64) -> Result<Value> {
    let request = serde_json::from_value(input.clone()).map_err(|_| {
        FabricError::new(codes::INVALID, "Invalid resource placement requirements.")
    })?;
    advise(inventory, request, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registered;

    #[test]
    fn chat_placement_uses_the_registered_binding_and_refuses_undelegated_execution() {
        let config = json!({
            "home_roots":[{"resource_id":"source","name":"Source","path":"/work","filesystem_id":"disk"}],
            "grants":[{"id":"read","node_id":"home","resource_id":"source","capabilities":["workspace.read"]}],
            "workspaces":[{"id":"project","name":"Project","bindings":[
                {"alias":"files","node_id":"home","resource_id":"source","mode":"read_only","primary":true}
            ]}]
        });
        let inventory =
            registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let input = json!({"workspace_id":"project","path":"files/hello.txt"});
        let answer = advise(
            &inventory,
            serde_json::from_value(input.clone()).unwrap(),
            1.0,
        )
        .unwrap();
        assert_eq!(
            answer,
            json!({
                "evidence":"authorized_resource_placement",
                "storage":{"node":"home","resource":"source","transport":"local"}
            })
        );
        let mut command = input;
        command["execute"] = json!(true);
        let denied = advise(&inventory, serde_json::from_value(command).unwrap(), 1.0).unwrap_err();
        assert!(
            denied
                .reasons
                .iter()
                .any(|reason| reason.contains("workspace.exec")),
            "{denied:?}"
        );
    }
}
