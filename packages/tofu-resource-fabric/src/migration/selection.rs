//! Resolve a chat move against the owner's registrations. Execution checks
//! current capabilities and transport again before touching the workspace.

use super::{WorkspaceEndpoint, WorkspaceMove};
use crate::{
    capability::{capability, WORKSPACE_READ, WORKSPACE_WRITE},
    changes::ChangeIntent,
    domain::{Node, Resource},
    error::{codes, FabricError, Result},
    path::RootPath,
    workspace::{binding_uri, parse_workspace_uri, WORKSPACE_URI_PREFIX},
    Inventory, NodeId, ResourceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMoveSelection {
    pub workspace: String,
    pub destination_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewedRoot {
    node: NodeId,
    node_name: String,
    resource: ResourceId,
    path: String,
    filesystem: String,
}

impl ReviewedRoot {
    fn from_resource(node: &Node, resource: &Resource) -> Option<Self> {
        let workspace = resource.workspace.as_ref()?;
        Some(Self {
            node: node.id.clone(),
            node_name: node.name.clone(),
            resource: resource.id.clone(),
            path: workspace.root.path.clone(),
            filesystem: workspace.filesystem_id.clone(),
        })
    }

    fn matches(&self, endpoint: &WorkspaceEndpoint) -> bool {
        self.node == endpoint.node
            && self.resource == endpoint.resource
            && self.path == endpoint.root
            && self.filesystem == endpoint.filesystem
    }

    fn view(&self) -> Value {
        json!({"node":self.node, "name":self.node_name, "path":self.path})
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMoveReview {
    pub selection: WorkspaceMoveSelection,
    workspace_name: String,
    address: String,
    source: ReviewedRoot,
    destination: ReviewedRoot,
}

impl WorkspaceMoveReview {
    pub fn view(&self) -> Value {
        json!({
            "workspace_name":self.workspace_name,
            "address":self.address,
            "source":self.source.view(),
            "destination":self.destination.view(),
        })
    }

    pub fn matches(&self, placement: &WorkspaceMove) -> bool {
        self.address == binding_uri(&placement.workspace, &placement.before)
            && self.source.matches(&placement.source)
            && self.destination.matches(&placement.target)
    }
}

fn unique<T, I, F>(items: I, missing: FabricError, ambiguity: &str, describe: F) -> Result<T>
where
    I: IntoIterator<Item = T>,
    F: Fn(&T) -> String,
{
    let mut items = items.into_iter();
    let first = items.next().ok_or(missing)?;
    let Some(second) = items.next() else {
        return Ok(first);
    };
    let mut reasons = [first, second]
        .into_iter()
        .chain(items)
        .map(|item| describe(&item))
        .collect::<Vec<_>>();
    reasons.sort();
    Err(FabricError::invalid(ambiguity).with_reasons(reasons))
}

impl WorkspaceMoveSelection {
    pub fn from_change_request(request: &Value) -> std::result::Result<Option<Self>, String> {
        let Some(selection) = request.get("selection") else {
            return Ok(None);
        };
        if request["operation"] != "move_workspace"
            || request.as_object().map_or(0, serde_json::Map::len) != 2
        {
            return Err(
                "Use move_workspace with either selection or explicit resource IDs.".into(),
            );
        }
        serde_json::from_value(selection.clone())
            .map(Some)
            .map_err(|_| "Specify the registered workspace and destination node.".into())
    }

    pub fn resolve(
        &self,
        inventory: &Inventory,
        now: f64,
    ) -> Result<(ChangeIntent, WorkspaceMoveReview)> {
        let source = self.workspace.trim();
        let (reference, address_alias) = if source.starts_with(WORKSPACE_URI_PREFIX) {
            let (id, alias, relative) = parse_workspace_uri(source)?;
            if !relative.is_empty() || self.alias.as_ref().is_some_and(|value| value != &alias) {
                return Err(FabricError::invalid(
                    "Specify one workspace binding address at its root.",
                ));
            }
            (id.to_string(), Some(alias))
        } else {
            (source.to_owned(), None)
        };
        let workspace_missing = || {
            FabricError::new(
                codes::UNKNOWN_WORKSPACE,
                "Use a registered workspace name or binding address.",
            )
        };
        let workspace = if let Some(workspace) = inventory
            .workspaces
            .iter()
            .find(|workspace| workspace.id.as_str() == reference)
        {
            workspace
        } else if address_alias.is_some() {
            return Err(workspace_missing());
        } else {
            let folded = reference.to_lowercase();
            unique(
                inventory
                    .workspaces
                    .iter()
                    .filter(|workspace| workspace.name.to_lowercase() == folded),
                workspace_missing(),
                "Several workspaces have that name. Choose the workspace ID.",
                |workspace| workspace.id.to_string(),
            )?
        };
        let binding = if let Some(alias) = address_alias.as_ref().or(self.alias.as_ref()) {
            workspace.binding_for_alias(alias).ok_or_else(|| {
                FabricError::new(
                    codes::UNKNOWN_ALIAS,
                    "Choose one of this workspace's bindings.",
                )
                .with_reasons(
                    workspace
                        .bindings
                        .iter()
                        .map(|binding| binding_uri(&workspace.id, binding)),
                )
            })?
        } else {
            unique(
                &workspace.bindings,
                FabricError::new(
                    codes::UNKNOWN_ALIAS,
                    "The workspace has no registered binding.",
                ),
                "Choose the binding to move.",
                |binding| binding_uri(&workspace.id, binding),
            )?
        };
        let (source_node, source_resource) = inventory
            .resource(&binding.resource_id)
            .filter(|(node, resource)| {
                node.id == binding.node_id
                    && inventory
                        .granted_capabilities_for_path(resource, "", now)
                        .is_ok_and(|grants| grants.contains(&capability(WORKSPACE_READ)))
            })
            .ok_or_else(|| {
                FabricError::new(
                    codes::CAPABILITY_MISSING,
                    "The source binding needs a read grant at its root.",
                )
            })?;
        let source =
            ReviewedRoot::from_resource(source_node, source_resource).ok_or_else(|| {
                FabricError::new(
                    codes::UNKNOWN_RESOURCE,
                    "The source binding has no registered storage root.",
                )
            })?;

        let node_reference = self.destination_node.trim();
        let node = if let Some(node) = inventory
            .nodes
            .iter()
            .find(|node| node.id.as_str() == node_reference)
        {
            node
        } else {
            let folded = node_reference.to_lowercase();
            unique(
                inventory
                    .nodes
                    .iter()
                    .filter(|node| node.name.to_lowercase() == folded),
                FabricError::new(codes::UNKNOWN_NODE, "Choose a registered destination node."),
                "Several nodes have that name. Choose the destination node ID.",
                |node| node.id.to_string(),
            )?
        };
        let requested_path = self
            .destination_path
            .as_ref()
            .map(RootPath::parse)
            .transpose()?;
        let target = unique(
            node.resources.iter().filter_map(|resource| {
                let root = resource.workspace.as_ref()?;
                if root.read_only
                    || requested_path
                        .as_ref()
                        .is_some_and(|path| path != &root.root)
                    || workspace
                        .bindings
                        .iter()
                        .any(|binding| binding.resource_id == resource.id)
                {
                    return None;
                }
                let grants = inventory
                    .granted_capabilities_for_path(resource, "", now)
                    .ok()?;
                (grants.contains(&capability(WORKSPACE_READ))
                    && grants.contains(&capability(WORKSPACE_WRITE)))
                .then_some(resource)
            }),
            FabricError::new(
                codes::NO_CANDIDATE,
                "Choose a registered destination directory with read and write grants at its root.",
            ),
            "Several destination directories match. Specify the exact destination path.",
            |resource| {
                resource
                    .workspace
                    .as_ref()
                    .expect("selected workspace root")
                    .root
                    .path
                    .clone()
            },
        )?;
        let destination =
            ReviewedRoot::from_resource(node, target).expect("selected workspace root");
        let intent = ChangeIntent::MoveWorkspace {
            workspace_id: workspace.id.clone(),
            alias: Some(binding.alias.clone()),
            target_resource_id: target.id.clone(),
        };
        Ok((
            intent,
            WorkspaceMoveReview {
                selection: self.clone(),
                workspace_name: workspace.name.clone(),
                address: binding_uri(&workspace.id, binding),
                source,
                destination,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registered;

    fn registered_workspaces() -> Value {
        json!({
            "home_roots": [
                {"resource_id":"source","name":"Active","path":"/work/active","filesystem_id":"active"},
                {"resource_id":"archive","name":"Archive","path":"/work/archive","filesystem_id":"archive"},
                {"resource_id":"spare","name":"Spare","path":"/work/spare","filesystem_id":"spare"}
            ],
            "workspaces":[{"id":"project","name":"Report Project","bindings":[
                {"alias":"project","node_id":"home","resource_id":"source","mode":"read_only","primary":true}
            ]}],
            "grants":[
                {"id":"source-read","node_id":"home","resource_id":"source","capabilities":["workspace.read"]},
                {"id":"archive-write","node_id":"home","resource_id":"archive","capabilities":["workspace.read","workspace.write"]},
                {"id":"spare-write","node_id":"home","resource_id":"spare","capabilities":["workspace.read","workspace.write"]}
            ]
        })
    }

    #[test]
    fn names_resolve_to_one_pinned_move_and_report_ambiguity_without_guessing() {
        let mut config = registered_workspaces();
        let inventory =
            registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let mut selection = WorkspaceMoveSelection {
            workspace: "report project".into(),
            destination_node: "Tofu Home".into(),
            alias: None,
            destination_path: None,
        };
        let ambiguity = selection.resolve(&inventory, 1.0).unwrap_err();
        assert_eq!(ambiguity.code, codes::INVALID);
        assert_eq!(ambiguity.reasons.len(), 2);
        assert!(ambiguity.reasons[0].contains("/work/archive"));
        assert!(ambiguity.reasons[1].contains("/work/spare"));

        selection.destination_path = Some("/work/archive".into());
        let (intent, review) = selection.resolve(&inventory, 1.0).unwrap();
        assert_eq!(
            review.view(),
            json!({
                "workspace_name": "Report Project", "address":"tofu://workspace/project/project/",
                "source":{"node":"home","name":"Tofu Home","path":"/work/active"},
                "destination":{"node":"home","name":"Tofu Home","path":"/work/archive"},
            })
        );
        let ChangeIntent::MoveWorkspace {
            workspace_id,
            alias,
            target_resource_id,
        } = intent
        else {
            panic!("a selection must resolve to the canonical move intent");
        };
        let plan = WorkspaceMove::plan(
            &inventory,
            &workspace_id,
            alias.as_deref(),
            &target_resource_id,
            true,
            1.0,
        )
        .unwrap();
        assert!(review.matches(&plan));
        config["home_roots"][1]["path"] = json!("/work/other");
        let changed =
            registered::project(config.as_object().unwrap(), vec![], vec![], 1.0).unwrap();
        let plan = WorkspaceMove::plan(
            &changed,
            &workspace_id,
            alias.as_deref(),
            &target_resource_id,
            true,
            1.0,
        )
        .unwrap();
        assert!(!review.matches(&plan));
        assert_eq!(
            selection.resolve(&changed, 1.0).unwrap_err().code,
            codes::NO_CANDIDATE
        );

        selection.workspace = "tofu://workspace/project/project/a-file.txt".into();
        assert_eq!(
            selection.resolve(&inventory, 1.0).unwrap_err().code,
            codes::INVALID
        );
    }
}
