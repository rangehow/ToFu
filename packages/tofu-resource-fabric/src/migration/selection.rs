//! Resolve a workspace move against registered roots and credential-bound
//! directory offers. Confirmation can stage a reviewed root for cutover.

use super::{WorkspaceEndpoint, WorkspaceMove};
use crate::{
    capability::{capability, WORKSPACE_READ, WORKSPACE_WRITE},
    changes::{register_workspace_move_root, ChangeIntent, NativeShare, WorkspaceExecutionReview},
    discovery::RootAccess,
    domain::{Node, Resource},
    error::{codes, FabricError, Result},
    path::RootPath,
    registered::{config_list, declared_workspace_roots},
    workspace::{
        binding_uri, parse_workspace_uri, DistributedWorkspace, WorkspaceBinding,
        WorkspaceRequirements, WORKSPACE_URI_PREFIX,
    },
    Inventory, NodeId, ResourceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMoveSelection {
    pub workspace: String,
    pub destination_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_digest: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace_exec: bool,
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

    fn identity(&self) -> (&NodeId, &ResourceId, &str, &str) {
        (&self.node, &self.resource, &self.path, &self.filesystem)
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
    #[serde(default, skip_serializing_if = "WorkspaceRequirements::is_empty")]
    pub requirements: WorkspaceRequirements,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination_share: Option<NativeShare>,
}

impl WorkspaceMoveReview {
    pub fn view(&self) -> Value {
        let mut view = json!({
            "workspace_name":self.workspace_name,
            "address":self.address,
            "source":self.source.view(),
            "destination":self.destination.view(),
        });
        if self.destination_share.is_some() {
            view["register_destination"] = json!(true);
        }
        view
    }

    pub fn pinned_selection(&self) -> Value {
        let mut selection = json!({
            "workspace":self.address,
            "destination_node":self.destination.node,
            "destination_directory":self.destination.resource,
            "placement_digest":self.placement_digest(),
        });
        if self.selection.workspace_exec {
            selection["workspace_exec"] = json!(true);
        }
        selection
    }

    pub fn review_request(&self) -> Value {
        json!({"operation":"move_workspace", "selection":self.pinned_selection()})
    }

    fn placement_digest(&self) -> String {
        let identity = json!([
            "workspace-move-placement-v1",
            self.address,
            self.source.identity(),
            self.destination.identity(),
            self.destination_share.is_some(),
        ]);
        let mut digest = Sha256::new();
        digest.update(identity.to_string());
        if self.selection.workspace_exec {
            digest.update(b"\0workspace.exec");
        }
        if !self.requirements.is_empty() {
            digest.update(b"\0workspace.requirements");
            digest.update(serde_json::json!(self.requirements).to_string());
        }
        format!("{:x}", digest.finalize())
    }

    pub fn destination_offer(&self) -> Option<(&NativeShare, &str)> {
        self.destination_share
            .as_ref()
            .map(|share| (share, self.destination.path.as_str()))
    }

    pub fn stage_destination(
        &self,
        config: Map<String, Value>,
    ) -> std::result::Result<Map<String, Value>, String> {
        match self.destination_offer() {
            Some((share, path)) => {
                register_workspace_move_root(config, share.root_id.as_str(), path, share)
            }
            None => Ok(config),
        }
    }

    pub fn destination_execution_review(
        &self,
        config: &Map<String, Value>,
        now: f64,
    ) -> std::result::Result<Option<WorkspaceExecutionReview>, String> {
        if !self.selection.workspace_exec {
            return Ok(None);
        }
        let mut config = self.stage_destination(config.clone())?;
        let (id, alias, _) =
            parse_workspace_uri(&self.address).map_err(|error| error.to_string())?;
        let mut workspaces: Vec<DistributedWorkspace> = config_list(&config, "workspaces")?;
        let binding = workspaces
            .iter_mut()
            .find(|workspace| workspace.id == id)
            .and_then(|workspace| {
                workspace
                    .bindings
                    .iter_mut()
                    .find(|binding| binding.alias == alias)
            })
            .filter(|binding| {
                binding.node_id == self.source.node && binding.resource_id == self.source.resource
            })
            .ok_or("The workspace binding changed during execution review.")?;
        binding.node_id = self.destination.node.clone();
        binding.resource_id = self.destination.resource.clone();
        config.insert("workspaces".into(), json!(workspaces));
        ChangeIntent::EnableWorkspaceExecution {
            workspace: self.address.clone(),
            alias: None,
        }
        .review_workspace_execution(&config, now)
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
    pub fn schema(description: &str) -> Value {
        json!({
            "type":"object",
            "description": description,
            "properties":{
                "workspace":{"type":"string","description":"Registered workspace name, ID, or tofu://workspace root binding address."},
                "destination_node":{"type":"string","description":"Destination node name or ID."},
                "destination_path":{"type":"string","description":"Exact destination path. Omit when the eligible directory is unambiguous."},
                "destination_directory":{"type":"string","description":"Destination directory name or ID from the resource catalog. Use this or destination_path."},
                "alias":{"type":"string","description":"Binding alias when the workspace has several bindings and no binding address was supplied."},
                "placement_digest":{"type":"string","description":"Copy from workspace_move.review_request to keep the review tied to the checked roots and permissions."},
                "workspace_exec":{"type":"boolean","description":"Request execution permission on the target directory in the move review, only when the owner explicitly requests it."}
            },
            "required":["workspace","destination_node"],
            "additionalProperties":false
        })
    }

    pub fn destination_node<'a>(&self, inventory: &'a Inventory) -> Result<&'a Node> {
        let reference = self.destination_node.trim();
        if let Some(node) = inventory
            .nodes
            .iter()
            .find(|node| node.id.as_str() == reference)
        {
            return Ok(node);
        }
        let folded = reference.to_lowercase();
        unique(
            inventory
                .nodes
                .iter()
                .filter(|node| node.name.to_lowercase() == folded),
            FabricError::new(codes::UNKNOWN_NODE, "Choose a destination node."),
            "Several nodes have that name. Choose the destination node ID.",
            |node| node.id.to_string(),
        )
    }

    pub fn resolve(
        &self,
        inventory: &Inventory,
        now: f64,
    ) -> Result<(ChangeIntent, WorkspaceMoveReview)> {
        let (workspace, binding, source) =
            resolve_source(inventory, &self.workspace, self.alias.as_deref(), now)?;
        let node = self.destination_node(inventory)?;
        self.resolve_destination(inventory, workspace, binding, &source, node, now)
    }

    fn resolve_destination(
        &self,
        inventory: &Inventory,
        workspace: &DistributedWorkspace,
        binding: &WorkspaceBinding,
        source: &ReviewedRoot,
        node: &Node,
        now: f64,
    ) -> Result<(ChangeIntent, WorkspaceMoveReview)> {
        if self.destination_directory.is_some() && self.destination_path.is_some() {
            return Err(FabricError::invalid(
                "Choose a destination directory name, ID, or path.",
            ));
        }
        let requested_path = self
            .destination_path
            .as_ref()
            .map(RootPath::parse)
            .transpose()?;
        let requested_directory = self.destination_directory.as_deref().map(str::trim);
        let folded_directory = requested_directory.map(str::to_lowercase);
        let matches_directory = |id: &ResourceId, name: Option<&str>, path: &RootPath| {
            requested_path
                .as_ref()
                .is_none_or(|requested| requested == path)
                && (requested_directory.is_none()
                    || requested_directory == Some(id.as_str())
                    || name.is_some_and(|name| Some(name.to_lowercase()) == folded_directory))
        };
        let no_destination = || {
            FabricError::new(
            codes::NO_CANDIDATE,
            "Choose a writable registered directory or a current writable directory advertised by the destination node.",
        )
        };
        let target = unique(
            node.resources.iter().filter_map(|resource| {
                let root = resource.workspace.as_ref()?;
                if root.read_only
                    || !matches_directory(&resource.id, Some(&resource.name), &root.root)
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
            no_destination(),
            "Several destination directories match. Choose the directory ID or exact path.",
            |resource| {
                resource
                    .workspace
                    .as_ref()
                    .expect("selected workspace root")
                    .root
                    .path
                    .clone()
            },
        );
        let (destination, destination_share) = match target {
            Ok(target) => (
                ReviewedRoot::from_resource(node, target).expect("selected workspace root"),
                None,
            ),
            Err(error)
                if error.code == codes::NO_CANDIDATE && node.id != inventory.home.node_id =>
            {
                let roots = inventory
                    .manifest(&node.id)
                    .map_or(&[][..], |manifest| declared_workspace_roots(manifest, now));
                let root = unique(
                    roots.iter().filter(|root| {
                        root.access == RootAccess::ReadWrite
                            && inventory.resource(&root.id).is_none()
                            && !node.resources.iter().any(|resource| {
                                resource.workspace.as_ref().is_some_and(|registered| registered.root.path == root.path)
                            })
                            && RootPath::parse(&root.path).is_ok_and(|path| {
                                path.platform == crate::path::RootPlatform::Posix
                                    && path.path == root.path && path.path != "/"
                                    && matches_directory(&root.id, root.name.as_deref(), &path)
                            })
                    }),
                    no_destination(),
                    "Several writable advertised directories match. Choose the directory ID or exact path.",
                    |root| format!("{} ({})", root.id, root.path),
                )?;
                (
                    ReviewedRoot {
                        node: node.id.clone(),
                        node_name: node.name.clone(),
                        resource: root.id.clone(),
                        path: root.path.clone(),
                        filesystem: root.filesystem_id.clone(),
                    },
                    Some(NativeShare {
                        node_id: node.id.clone(),
                        root_id: root.id.clone(),
                        filesystem_id: root.filesystem_id.clone(),
                    }),
                )
            }
            Err(error) => return Err(error),
        };
        let intent = ChangeIntent::MoveWorkspace {
            workspace_id: workspace.id.clone(),
            alias: Some(binding.alias.clone()),
            target_resource_id: destination.resource.clone(),
        };
        let review = WorkspaceMoveReview {
            selection: self.clone(),
            workspace_name: workspace.name.clone(),
            address: binding_uri(&workspace.id, binding),
            source: source.clone(),
            destination,
            requirements: workspace.requirements.clone(),
            destination_share,
        };
        if self
            .placement_digest
            .as_ref()
            .is_some_and(|checked| checked != &review.placement_digest())
        {
            return Err(FabricError::new(
                codes::NO_CANDIDATE,
                "The workspace roots or saved requirements changed since preflight. Check the move again before opening a review.",
            ));
        }
        Ok((intent, review))
    }
}

fn resolve_source<'a>(
    inventory: &'a Inventory,
    workspace: &str,
    selected_alias: Option<&str>,
    now: f64,
) -> Result<(&'a DistributedWorkspace, &'a WorkspaceBinding, ReviewedRoot)> {
    let source = workspace.trim();
    let (reference, address_alias) = if source.starts_with(WORKSPACE_URI_PREFIX) {
        let (id, alias, relative) = parse_workspace_uri(source)?;
        if !relative.is_empty() || selected_alias.is_some_and(|value| value != alias) {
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
    let binding = if let Some(alias) = address_alias.as_deref().or(selected_alias) {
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
    let source = ReviewedRoot::from_resource(source_node, source_resource).ok_or_else(|| {
        FabricError::new(
            codes::UNKNOWN_RESOURCE,
            "The source binding has no registered storage root.",
        )
    })?;
    Ok((workspace, binding, source))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMoveSearch {
    workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace_exec: bool,
}

pub struct WorkspaceMoveCandidates {
    pub placements: Vec<(ChangeIntent, WorkspaceMoveReview)>,
    pub unresolved: Vec<String>,
}

impl WorkspaceMoveSearch {
    pub fn candidates(&self, inventory: &Inventory, now: f64) -> Result<WorkspaceMoveCandidates> {
        let (workspace, binding, source) =
            resolve_source(inventory, &self.workspace, self.alias.as_deref(), now)?;
        let address = binding_uri(&workspace.id, binding);
        let mut placements = Vec::new();
        let mut unresolved = Vec::new();
        for node in &inventory.nodes {
            if node.id == source.node
                || !(node
                    .resources
                    .iter()
                    .any(|resource| resource.workspace.is_some())
                    || inventory.manifest(&node.id).is_some_and(|manifest| {
                        !declared_workspace_roots(manifest, now).is_empty()
                    }))
            {
                continue;
            }
            let selection = WorkspaceMoveSelection {
                workspace: address.clone(),
                destination_node: node.id.to_string(),
                destination_path: None,
                destination_directory: None,
                alias: None,
                placement_digest: None,
                workspace_exec: self.workspace_exec,
            };
            match selection.resolve_destination(inventory, workspace, binding, &source, node, now) {
                Ok(candidate) => placements.push(candidate),
                Err(error) => unresolved.push(format!("{}: {error}", node.id)),
            }
        }
        placements.sort_unstable_by(|(_, left), (_, right)| {
            let rank = |review: &WorkspaceMoveReview| {
                (
                    review.destination_offer().is_some(),
                    review.destination.node != inventory.home.node_id,
                )
            };
            rank(left)
                .cmp(&rank(right))
                .then_with(|| left.destination.node.cmp(&right.destination.node))
        });
        Ok(WorkspaceMoveCandidates {
            placements,
            unresolved,
        })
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
    fn a_move_can_stage_one_advertised_root_without_creating_a_second_binding() {
        let config = registered_workspaces();
        let config = config.as_object().unwrap();
        let node = crate::inventory::NativeNodeProjection {
            node_id: NodeId::parse("backup").unwrap(),
            name: "Backup".into(),
            online: true,
            labels: Default::default(),
            roots: vec![],
            model_services: vec![],
            compute: vec![],
            tiers: ["write".into()].into(),
            read_write: true,
        };
        let manifest = serde_json::from_value(json!({
            "schema":"tofu.node-manifest/v1",
            "protocol":{"bridge_version":1,"features":{"workspace_transfer":1}},
            "node":{"id":"backup","name":"Backup","kind":"server","platform":"linux","architecture":"x86_64"},
            "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":1.0,"ttl_seconds":300},
            "storage":{"roots":[
                {"id":"backup.reports","name":"Archive","path":"/archive/reports","access":"read_write","filesystem_id":"backup-volume"},
                {"id":"backup.other","name":"Archive","path":"/archive/other","access":"read_write","filesystem_id":"backup-volume"},
                {"id":"backup.locked","name":"Locked","path":"/archive/locked","access":"read_only","filesystem_id":"backup-volume"}
            ]},
            "models":[],"services":[],"capabilities":[]
        })).unwrap();
        let inventory =
            registered::project(config, vec![node.clone()], vec![manifest], 2.0).unwrap();
        let mut selection = WorkspaceMoveSelection {
            workspace: "Report Project".into(),
            destination_node: "Backup".into(),
            destination_path: None,
            destination_directory: None,
            alias: None,
            placement_digest: None,
            workspace_exec: false,
        };
        let search = WorkspaceMoveSearch {
            workspace: selection.workspace.clone(),
            alias: None,
            workspace_exec: false,
        };
        let candidates = search.candidates(&inventory, 2.0).unwrap();
        assert!(candidates.placements.is_empty());
        assert_eq!(candidates.unresolved.len(), 1);
        assert!(candidates.unresolved[0].contains("backup.reports"));
        assert!(candidates.unresolved[0].contains("backup.other"));

        let error = selection.resolve(&inventory, 2.0).unwrap_err();
        assert_eq!(error.code, codes::INVALID);
        assert_eq!(error.reasons.len(), 2);
        selection.destination_directory = Some("Locked".into());
        assert_eq!(
            selection.resolve(&inventory, 2.0).unwrap_err().code,
            codes::NO_CANDIDATE
        );
        selection.destination_directory = Some("backup.reports".into());
        let (_, review) = selection.resolve(&inventory, 2.0).unwrap();
        eprintln!(
            "Advertised destination move review: {} compact JSON bytes",
            serde_json::to_vec(&review).unwrap().len()
        );
        assert_eq!(review.view()["destination"]["path"], "/archive/reports");
        assert_eq!(review.view()["register_destination"], true);
        assert_eq!(
            selection.resolve(&inventory, 302.0).unwrap_err().code,
            codes::NO_CANDIDATE
        );
        assert!(config.get("native_roots").is_none());
        let mut staged = review.stage_destination(config.clone()).unwrap();
        assert_eq!(staged["workspaces"], config["workspaces"]);
        assert_eq!(
            staged["grants"][3]["capabilities"],
            json!(["workspace.read", "workspace.search", "workspace.write"])
        );
        let projected = registered::project(&staged, vec![node], inventory.manifests, 2.0).unwrap();
        let movement = WorkspaceMove::plan(
            &projected,
            &crate::WorkspaceId::parse("project").unwrap(),
            Some("project"),
            &ResourceId::parse("backup.reports").unwrap(),
            true,
            2.0,
        )
        .unwrap();
        assert!(review.matches(&movement));
        movement.apply(&mut staged).unwrap();
        assert_eq!(staged["workspaces"].as_array().unwrap().len(), 1);
        assert_eq!(
            staged["workspaces"][0]["bindings"][0]["resource_id"],
            "backup.reports"
        );
        assert!(review.stage_destination(staged).is_err());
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
            destination_directory: None,
            placement_digest: None,
            workspace_exec: false,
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
        let request = review.review_request();
        let pinned: WorkspaceMoveSelection =
            serde_json::from_value(request["selection"].clone()).unwrap();
        assert_eq!(
            pinned.resolve(&inventory, 1.0).unwrap().1.view(),
            review.view()
        );
        assert!(review
            .destination_execution_review(config.as_object().unwrap(), 1.0)
            .unwrap()
            .is_none());
        let mut escalated = pinned.clone();
        escalated.workspace_exec = true;
        assert!(escalated.resolve(&inventory, 1.0).is_err());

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
        let stale = pinned.resolve(&changed, 1.0).unwrap_err();
        assert_eq!(stale.code, codes::NO_CANDIDATE);
        assert!(stale.message.contains("changed since preflight"));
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
