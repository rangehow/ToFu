//! Ask the existing Resource Fabric planners for compact, read-only advice.
use crate::{
    command_services::CommandServices,
    error::{codes, FabricError, Result},
    joint_placement::{place_joint, JointPlacementRequest},
    network::{place_network, service_exports::DataClassification, NetworkPlacementRequest},
    placement::{PlacementDecision, PlacementRequest},
    policy::{OperationKind, PlacementPolicy},
    workspace::{encode_path, locate, parse_workspace_uri, LocatedPath, WORKSPACE_URI_PREFIX},
    Inventory, ResourceId, ServiceId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn schema() -> Value {
    json!({
        "type":"object",
        "description":"Plan where registered resources can be used. Returns logical addresses and approved command arguments without running anything.",
        "properties":{
            "workspace":{"type":"string","description":"Registered workspace name, ID, or tofu://workspace binding address."},
            "workspace_id":{"type":"string","description":"The registered workspace ID. Use this or workspace."},
            "path":{"type":"string","description":"The workspace-relative logical path when a binding must be selected."},
            "execute":{"type":"boolean","description":"Check whether run_command can use the selected paired workspace."},
            "services":{"type":"object","additionalProperties":{"type":"string"},"description":"With execute, map environment names to approved tofu://service TCP addresses."},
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

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdviceRequest {
    workspace: Option<String>,
    workspace_id: Option<WorkspaceId>,
    path: Option<String>,
    #[serde(default)]
    execute: bool,
    services: Option<Value>,
    #[serde(default)]
    runtimes: std::collections::BTreeSet<String>,
    model_resource_id: Option<ResourceId>,
    service_id: Option<ServiceId>,
    network: Option<Network>,
}

#[derive(Debug, Deserialize, Serialize)]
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

impl AdviceRequest {
    pub fn parse(input: &Value) -> Result<Self> {
        serde_json::from_value(input.clone())
            .map_err(|_| FabricError::invalid("Invalid resource placement requirements."))
    }

    fn locate_workspace(&self, inventory: &Inventory) -> Result<Option<(LocatedPath, String)>> {
        if self.workspace.is_some() && self.workspace_id.is_some() {
            return Err(FabricError::invalid("Use workspace or workspace_id."));
        }
        let (id, path) = if let Some(reference) = self.workspace.as_deref() {
            let reference = reference.trim();
            if reference.starts_with(WORKSPACE_URI_PREFIX) {
                if self.path.is_some() {
                    return Err(FabricError::invalid(
                        "Include the relative path in the workspace address.",
                    ));
                }
                let (id, alias, relative) = parse_workspace_uri(reference)?;
                if !inventory
                    .workspace(&id)
                    .is_some_and(|workspace| workspace.binding_for_alias(&alias).is_some())
                {
                    return Err(FabricError::new(
                        codes::UNKNOWN_ALIAS,
                        "Choose a registered workspace binding address.",
                    ));
                }
                (id, format!("{alias}/{relative}"))
            } else {
                let workspace = if let Some(workspace) = inventory
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id.as_str() == reference)
                {
                    workspace
                } else {
                    let reference = reference.to_lowercase();
                    let mut matches = inventory
                        .workspaces
                        .iter()
                        .filter(|workspace| workspace.name.to_lowercase() == reference);
                    let workspace = matches.next().ok_or_else(|| {
                        FabricError::new(codes::UNKNOWN_WORKSPACE, "Choose a registered workspace.")
                    })?;
                    if let Some(second) = matches.next() {
                        return Err(FabricError::invalid(
                            "Several workspaces have that name. Choose its ID or binding address.",
                        )
                        .with_reasons(
                            [workspace, second]
                                .into_iter()
                                .chain(matches)
                                .map(|workspace| workspace.id.to_string()),
                        ));
                    }
                    workspace
                };
                (workspace.id.clone(), self.path.clone().unwrap_or_default())
            }
        } else if let Some(id) = &self.workspace_id {
            (id.clone(), self.path.clone().unwrap_or_default())
        } else {
            return Ok(None);
        };
        let path = if path.is_empty() {
            inventory
                .workspace(&id)
                .and_then(|workspace| workspace.bindings.iter().find(|binding| binding.primary))
                .map_or(path, |binding| binding.alias.clone())
        } else {
            path
        };
        Ok(Some((locate(inventory, &id, &path)?, path)))
    }
}

#[derive(Debug)]
pub struct CommandAdvice {
    pub cwd: String,
    pub services: CommandServices,
}

impl CommandAdvice {
    pub fn arguments(&self) -> Value {
        let mut arguments = json!({"cwd":self.cwd});
        if !self.services.is_empty() {
            arguments["services"] = json!(self.services.addresses());
        }
        arguments
    }
}

#[derive(Debug)]
pub struct Advice {
    pub summary: Value,
    pub command: Option<CommandAdvice>,
}

pub fn advise(inventory: &Inventory, request: AdviceRequest, now: f64) -> Result<Advice> {
    if request.workspace.is_none()
        && request.workspace_id.is_none()
        && (request.execute || request.path.is_some())
    {
        return Err(FabricError::invalid("Select a registered workspace first."));
    }
    let services = CommandServices::from_tool(request.services.as_ref())
        .map_err(|error| FabricError::invalid(error.to_string()))?;
    if !request.execute && (!request.runtimes.is_empty() || !services.is_empty()) {
        return Err(FabricError::invalid(
            "Runtime and command service requirements need an execution request.",
        ));
    }
    let location = request.locate_workspace(inventory)?;
    if location.is_none()
        && request.model_resource_id.is_none()
        && request.service_id.is_none()
        && request.network.is_none()
    {
        return Err(FabricError::invalid(
            "Choose a workspace, model, service, or observed network target.",
        ));
    }
    // An address follows its binding. Another node with a shared mount must
    // never be presented as the execution target for this address.
    let workspace = |operation| {
        location.as_ref().map(|(located, path)| {
            placement(
                operation,
                Some(located.workspace_id.clone()),
                Some(path.clone()),
                Some(located.resource.clone()),
            )
        })
    };
    let address = location.as_ref().map(|(located, _)| {
        format!(
            "{WORKSPACE_URI_PREFIX}{}/{}/{}",
            located.workspace_id,
            located.alias,
            encode_path(&located.relative)
        )
    });
    let plan = place_joint(
        inventory,
        &JointPlacementRequest {
            storage: workspace(OperationKind::Read),
            execution: request
                .execute
                .then(|| workspace(OperationKind::Execute))
                .flatten(),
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
    if let Some(decision) = plan.storage {
        output["storage"] = destination(decision);
        output["storage"]["address"] = json!(address);
    }
    if let Some(decision) = plan.execution {
        output["execution"] = destination(decision);
    }
    if let Some(decision) = plan.model {
        output["model"] = destination(decision);
    }
    if let Some(service) = plan.service {
        output["service"] = json!({"id": service.service_id, "node": service.node_id});
    }
    let command = address
        .filter(|_| request.execute)
        .map(|cwd| CommandAdvice { cwd, services });
    Ok(Advice {
        summary: output,
        command,
    })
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
            answer.summary,
            json!({
                "evidence":"authorized_resource_placement",
                "storage":{"node":"home","resource":"source","transport":"local","address":"tofu://workspace/project/files/hello.txt"}
            })
        );
        let alternate =
            AdviceRequest::parse(&json!({"workspace":"Project","path":"files/with space.txt"}))
                .unwrap();
        let by_name = advise(&inventory, alternate, 1.0).unwrap();
        assert_eq!(
            by_name.summary["storage"]["address"],
            "tofu://workspace/project/files/with%20space.txt"
        );
        let uri = AdviceRequest::parse(
            &json!({"workspace":"tofu://workspace/project/files/with%20space.txt"}),
        )
        .unwrap();
        assert_eq!(
            advise(&inventory, uri, 1.0).unwrap().summary,
            by_name.summary
        );
        let unknown =
            AdviceRequest::parse(&json!({"workspace":"tofu://workspace/project/unknown/"}))
                .unwrap();
        assert_eq!(
            advise(&inventory, unknown, 1.0).unwrap_err().code,
            codes::UNKNOWN_ALIAS
        );
        let mut multiple = config;
        multiple["home_roots"].as_array_mut().unwrap().push(json!({
            "resource_id":"archive","name":"Archive","path":"/archive","filesystem_id":"archive-disk"
        }));
        multiple["grants"].as_array_mut().unwrap().push(json!({
            "id":"archive-read","node_id":"home","resource_id":"archive","capabilities":["workspace.read"]
        }));
        multiple["workspaces"][0]["bindings"].as_array_mut().unwrap().push(json!({
            "alias":"archive","node_id":"home","resource_id":"archive","mode":"read_only","primary":false
        }));
        let primary =
            registered::project(multiple.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let by_workspace = AdviceRequest::parse(&json!({"workspace":"Project"})).unwrap();
        assert_eq!(
            advise(&primary, by_workspace, 1.0).unwrap().summary["storage"]["address"],
            "tofu://workspace/project/files/"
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
