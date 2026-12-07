//! Pin execution reviews to the configured storage root and its live logical
//! bindings at the reviewed configuration revision.

use super::{ChangeIntent, NativeShare, WorkspaceRegistration};
use crate::{
    capability::{capability, WORKSPACE_EXEC, WORKSPACE_WRITE},
    domain::Grant,
    inventory::{resource_id_for, RootProjection},
    path::{RootPath, RootPlatform},
    registered::{config_list, NativeRootRegistration},
    workspace::{binding_uri, DistributedWorkspace, WorkspaceMode, WorkspaceSelector},
    NodeId, ResourceId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExecutionReview {
    pub node_id: NodeId,
    pub path: String,
    resource_id: ResourceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filesystem_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preferred_address: Option<String>,
    addresses: Vec<String>,
}

impl WorkspaceExecutionReview {
    pub fn native_share(&self) -> Option<NativeShare> {
        Some(NativeShare {
            node_id: self.node_id.clone(),
            root_id: self.resource_id.clone(),
            filesystem_id: self.filesystem_id.clone()?,
        })
    }

    pub fn matches_workspace_move(&self, movement: &crate::migration::WorkspaceMove) -> bool {
        self.node_id == movement.target.node
            && self.resource_id == movement.target.resource
            && self.path == movement.target.root
            && match &self.filesystem_id {
                Some(filesystem) => filesystem == &movement.target.filesystem,
                None => self.node_id.as_str() == "home",
            }
            && self.preferred_address.as_deref()
                == Some(binding_uri(&movement.workspace, &movement.after).as_str())
    }

    pub fn apply(
        &self,
        config: Map<String, Value>,
        now: f64,
    ) -> Result<Map<String, Value>, String> {
        enable_workspace_execution(
            config,
            self.node_id.as_str(),
            self.resource_id.as_str(),
            Some(now),
        )
    }

    pub fn apply_to(&self, config: &mut Map<String, Value>, now: f64) -> Result<(), String> {
        enable_workspace_execution_in(
            config,
            self.node_id.as_str(),
            self.resource_id.as_str(),
            Some(now),
        )
    }

    pub(super) fn view(&self, preview: &mut Value) -> Result<Value, String> {
        let fields = preview.as_object_mut().expect("workspace preview object");
        fields.insert("resource_id".into(), json!(self.resource_id));
        fields.remove("workspace_id");
        fields.remove("address");
        if let Some(address) = self.preferred_address.as_ref() {
            let (workspace, _, _) = crate::workspace::parse_workspace_uri(address)
                .map_err(|error| error.to_string())?;
            fields.insert("workspace_id".into(), json!(workspace));
            fields.insert("address".into(), json!(address));
        }
        Ok(json!({ "node_id": self.node_id, "path": self.path, "addresses": self.addresses }))
    }
}

struct Target {
    node_id: NodeId,
    resource_id: ResourceId,
    path: String,
    filesystem_id: Option<String>,
}

impl Target {
    fn from_root(
        node_id: NodeId,
        resource_id: ResourceId,
        root: RootProjection,
        native: bool,
    ) -> Result<Self, String> {
        if root.read_only {
            return Err("Execution requires a writable workspace root.".into());
        }
        let path = RootPath::parse(&root.path).map_err(|error| error.to_string())?;
        if path.platform != RootPlatform::Posix || path.path == "/" {
            return Err("Choose an absolute POSIX project directory.".into());
        }
        let filesystem_id = if native {
            Some(root.filesystem_id.filter(|id| !id.is_empty()).ok_or(
                "Register the paired directory with its advertised storage identity first.",
            )?)
        } else {
            None
        };
        Ok(Self {
            node_id,
            resource_id,
            path: path.path,
            filesystem_id,
        })
    }

    fn review(
        self,
        config: &Map<String, Value>,
        workspaces: &[DistributedWorkspace],
        selected: Option<(&WorkspaceId, &str)>,
        now: f64,
    ) -> Result<WorkspaceExecutionReview, String> {
        let write = capability(WORKSPACE_WRITE);
        let grants: Vec<Grant> = config_list(config, "grants")?;
        if !grants.iter().any(|grant| {
            grant.node_id == self.node_id
                && grant.resource_id == self.resource_id
                && grant.active(now)
                && grant.capabilities.contains(&write)
        }) {
            return Err("Approve workspace write access before adding command execution.".into());
        }
        let mut addresses = Vec::new();
        let mut preferred = None;
        for workspace in workspaces {
            for binding in &workspace.bindings {
                if binding.node_id == self.node_id
                    && binding.resource_id == self.resource_id
                    && binding.mode == WorkspaceMode::ReadWrite
                {
                    let address = binding_uri(&workspace.id, binding);
                    if selected
                        .is_some_and(|(id, alias)| id == &workspace.id && alias == binding.alias)
                    {
                        preferred = Some(address.clone());
                    }
                    addresses.push(address);
                }
            }
        }
        addresses.sort_unstable();
        addresses.dedup();
        if preferred.is_none() && addresses.len() == 1 {
            preferred = Some(addresses[0].clone());
        }
        Ok(WorkspaceExecutionReview {
            node_id: self.node_id,
            path: self.path,
            resource_id: self.resource_id,
            filesystem_id: self.filesystem_id,
            preferred_address: preferred,
            addresses,
        })
    }
}

impl WorkspaceRegistration<'_> {
    fn find_execution_target(&self, config: &Map<String, Value>) -> Result<Option<Target>, String> {
        if let Some(share) = self.native {
            let roots: Vec<NativeRootRegistration> = config_list(config, "native_roots")?;
            roots
                .into_iter()
                .find(|entry| {
                    entry.node_id == share.node_id
                        && entry.root.resource_id.as_ref() == Some(&share.root_id)
                        && entry.root.path == self.root
                        && entry.root.filesystem_id.as_deref() == Some(share.filesystem_id.as_str())
                        && !entry.root.read_only
                })
                .map(|entry| {
                    Target::from_root(
                        share.node_id.clone(),
                        share.root_id.clone(),
                        entry.root,
                        true,
                    )
                })
                .transpose()
        } else {
            let node_id = NodeId::parse("home").expect("stable Home ID");
            let roots: Vec<RootProjection> = config_list(config, "home_roots")?;
            let mut roots = roots
                .into_iter()
                .filter(|root| root.path == self.root && !root.read_only);
            let Some(root) = roots.next() else {
                return Ok(None);
            };
            if roots.next().is_some() {
                return Err("Several registrations use that Home directory. Choose the logical workspace for execution approval.".into());
            }
            let resource_id = resource_id_for(&node_id, &root.name, root.resource_id.as_ref())
                .map_err(|error| error.to_string())?;
            Target::from_root(node_id, resource_id, root, false).map(Some)
        }
    }

    pub(super) fn existing_execution_resource(
        &self,
        config: &Map<String, Value>,
    ) -> Result<Option<(NodeId, ResourceId)>, String> {
        Ok(self
            .find_execution_target(config)?
            .map(|target| (target.node_id, target.resource_id)))
    }
}

impl ChangeIntent {
    pub fn review_workspace_execution(
        &self,
        config: &Map<String, Value>,
        now: f64,
    ) -> Result<Option<WorkspaceExecutionReview>, String> {
        match self {
            Self::EnableWorkspaceExecution { workspace, alias } => {
                let workspaces = config_list(config, "workspaces")?;
                let selector = WorkspaceSelector {
                    workspace: workspace.clone(),
                    path: alias.clone(),
                };
                let (workspace_id, alias, relative) = selector
                    .resolve(&workspaces)
                    .map_err(|error| error.to_string())?;
                if !relative.is_empty() {
                    return Err("Choose a workspace binding root for execution approval.".into());
                }
                let binding = workspaces
                    .iter()
                    .find(|workspace| workspace.id == workspace_id)
                    .and_then(|workspace| workspace.binding_for_alias(&alias))
                    .filter(|binding| binding.mode == WorkspaceMode::ReadWrite)
                    .ok_or("Choose a writable workspace binding for execution approval.")?;
                let node_id = &binding.node_id;
                let resource_id = &binding.resource_id;
                let root = if node_id.as_str() == "home" {
                    let roots: Vec<RootProjection> = config_list(config, "home_roots")?;
                    let mut matching = None;
                    for root in roots {
                        if resource_id_for(node_id, &root.name, root.resource_id.as_ref())
                            .map_err(|error| error.to_string())?
                            == *resource_id
                        {
                            matching = Some(root);
                            break;
                        }
                    }
                    matching
                } else {
                    let roots: Vec<NativeRootRegistration> = config_list(config, "native_roots")?;
                    roots
                        .into_iter()
                        .find(|entry| {
                            &entry.node_id == node_id
                                && entry.root.resource_id.as_ref() == Some(resource_id)
                        })
                        .map(|entry| entry.root)
                }
                .ok_or(
                    "Choose a workspace on Home or a registered paired directory for execution.",
                )?;
                let target = Target::from_root(
                    node_id.clone(),
                    resource_id.clone(),
                    root,
                    node_id.as_str() != "home",
                )?;
                target
                    .review(config, &workspaces, Some((&workspace_id, &alias)), now)
                    .map(Some)
            }
            Self::RegisterWorkspace {
                name,
                workspace_root,
                workspace_exec: true,
                native,
                ..
            } => {
                let registration =
                    WorkspaceRegistration::new(name, workspace_root, native.as_ref())?;
                registration
                    .find_execution_target(config)?
                    .map(|target| {
                        let workspaces = config_list(config, "workspaces")?;
                        target.review(config, &workspaces, None, now)
                    })
                    .transpose()
            }
            _ => Ok(None),
        }
    }
}

pub(super) fn enable_workspace_execution(
    mut config: Map<String, Value>,
    node: &str,
    resource: &str,
    now: Option<f64>,
) -> Result<Map<String, Value>, String> {
    enable_workspace_execution_in(&mut config, node, resource, now)?;
    Ok(config)
}

fn enable_workspace_execution_in(
    config: &mut Map<String, Value>,
    node: &str,
    resource: &str,
    now: Option<f64>,
) -> Result<(), String> {
    let mut grants: Vec<Grant> = config_list(config, "grants")?;
    let write = capability(WORKSPACE_WRITE);
    let execute = capability(WORKSPACE_EXEC);
    let mut found = false;
    for grant in &mut grants {
        if grant.node_id.as_str() == node
            && grant.resource_id.as_str() == resource
            && now.map_or(!grant.revoked, |now| grant.active(now))
            && grant.capabilities.contains(&write)
        {
            grant.capabilities.insert(execute.clone());
            found = true;
        }
    }
    if !found {
        return Err("Approve workspace write access before adding command execution.".into());
    }
    config.insert("grants".into(), json!(grants));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Map<String, Value> {
        json!({
            "native_roots":[{"node_id":"archive","root":{
                "resource_id":"archive-reports","name":"Archived reports","path":"/archive/reports",
                "filesystem_id":"archive-volume"
            }}],
            "workspaces":[
                {"id":"reports","name":"Reports","bindings":[
                    {"alias":"live","node_id":"archive","resource_id":"archive-reports","mode":"read_write","primary":true}
                ]},
                {"id":"shared","name":"Shared","bindings":[
                    {"alias":"reports","node_id":"archive","resource_id":"archive-reports","mode":"read_write"}
                ]},
                {"id":"viewer","name":"Viewer","bindings":[
                    {"alias":"reports","node_id":"archive","resource_id":"archive-reports","mode":"read_only"}
                ]}
            ],
            "grants":[
                {"id":"write","node_id":"archive","resource_id":"archive-reports","path_prefix":"drafts",
                    "capabilities":["workspace.read","workspace.write"],"expires_at":10.0},
                {"id":"expired","node_id":"archive","resource_id":"archive-reports","path_prefix":"old",
                    "capabilities":["workspace.write"],"expires_at":1.0},
                {"id":"revoked","node_id":"archive","resource_id":"archive-reports",
                    "capabilities":["workspace.write"],"revoked":true},
                {"id":"read","node_id":"archive","resource_id":"archive-reports","capabilities":["workspace.read"]}
            ]
        }).as_object().unwrap().clone()
    }

    #[test]
    fn logical_execution_approval_pins_the_workspace_and_preserves_write_scope() {
        let config = config();
        let request = ChangeIntent::EnableWorkspaceExecution {
            workspace: "Reports".into(),
            alias: None,
        };
        let review = request
            .review_workspace_execution(&config, 2.0)
            .unwrap()
            .unwrap();
        let mut preview = request.preview().unwrap();
        assert_eq!(
            review.view(&mut preview).unwrap(),
            json!({
                "node_id":"archive", "path":"/archive/reports",
                "addresses":["tofu://workspace/reports/live/","tofu://workspace/shared/reports/"]
            })
        );
        assert_eq!(preview["address"], "tofu://workspace/reports/live/");
        assert_eq!(preview["workspace_id"], "reports");
        assert_eq!(
            review.native_share().unwrap().filesystem_id,
            "archive-volume"
        );
        assert!(review.apply(config.clone(), 10.0).is_err());
        let applied = review.apply(config.clone(), 2.0).unwrap();
        assert_eq!(applied["workspaces"], config["workspaces"]);
        assert_eq!(applied["native_roots"], config["native_roots"]);
        assert_eq!(
            applied["grants"][0]["capabilities"],
            json!(["workspace.exec", "workspace.read", "workspace.write"])
        );
        assert_eq!(applied["grants"][0]["path_prefix"], "drafts");
        assert_eq!(applied["grants"][0]["expires_at"], 10.0);
        let before: Vec<Grant> = config_list(&config, "grants").unwrap();
        let after: Vec<Grant> = config_list(&applied, "grants").unwrap();
        assert_eq!(after[1..], before[1..]);
        for workspace in ["Viewer", "tofu://workspace/reports/live/drafts"] {
            let request = ChangeIntent::EnableWorkspaceExecution {
                workspace: workspace.into(),
                alias: None,
            };
            assert!(request.review_workspace_execution(&config, 2.0).is_err());
        }
        eprintln!(
            "Workspace execution review: {} compact JSON bytes",
            serde_json::to_vec(&review).unwrap().len()
        );
    }

    #[test]
    fn physical_execution_upgrade_shows_only_real_writable_bindings() {
        let request = ChangeIntent::RegisterWorkspace {
            name: "Archived reports".into(),
            workspace_root: "/archive/reports".into(),
            workspace_exec: true,
            workspace_write: true,
            native: Some(NativeShare {
                node_id: NodeId::parse("archive").unwrap(),
                root_id: ResourceId::parse("archive-reports").unwrap(),
                filesystem_id: "archive-volume".into(),
            }),
        };
        let mut config = config();
        let mut preview = request.preview().unwrap();
        request
            .review_workspace_execution(&config, 2.0)
            .unwrap()
            .unwrap()
            .view(&mut preview)
            .unwrap();
        assert!(preview.get("address").is_none());
        assert!(preview.get("workspace_id").is_none());
        config["workspaces"].as_array_mut().unwrap().remove(1);
        let mut preview = request.preview().unwrap();
        request
            .review_workspace_execution(&config, 2.0)
            .unwrap()
            .unwrap()
            .view(&mut preview)
            .unwrap();
        assert_eq!(preview["address"], "tofu://workspace/reports/live/");
        config["workspaces"] = json!([]);
        let mut preview = request.preview().unwrap();
        let view = request
            .review_workspace_execution(&config, 2.0)
            .unwrap()
            .unwrap()
            .view(&mut preview)
            .unwrap();
        assert_eq!(view["addresses"], json!([]));
        assert!(preview.get("address").is_none());
    }

    #[test]
    fn logical_home_approval_distinguishes_registrations_of_the_same_directory() {
        let config = json!({
            "home_roots":[
                {"resource_id":"reports-data","name":"Reports","path":"/srv/reports"},
                {"resource_id":"other-data","name":"Shared reports","path":"/srv/reports"}
            ],
            "workspaces":[
                {"id":"reports","name":"Reports","bindings":[
                    {"alias":"files","node_id":"home","resource_id":"reports-data","mode":"read_write"}
                ]}
            ],
            "grants":[
                {"id":"reports-edit","node_id":"home","resource_id":"reports-data","capabilities":["workspace.write"]},
                {"id":"other-edit","node_id":"home","resource_id":"other-data","capabilities":["workspace.write"]}
            ]
        }).as_object().unwrap().clone();
        let physical = ChangeIntent::RegisterWorkspace {
            name: "Reports".into(),
            workspace_root: "/srv/reports".into(),
            workspace_exec: true,
            workspace_write: true,
            native: None,
        };
        assert!(physical
            .review_workspace_execution(&config, 1.0)
            .unwrap_err()
            .contains("Several registrations"));
        let logical = ChangeIntent::EnableWorkspaceExecution {
            workspace: "Reports".into(),
            alias: None,
        };
        let review = logical
            .review_workspace_execution(&config, 1.0)
            .unwrap()
            .unwrap();
        assert!(review.native_share().is_none());
        let applied = review.apply(config, 1.0).unwrap();
        assert_eq!(
            applied["grants"][0]["capabilities"],
            json!(["workspace.exec", "workspace.write"])
        );
        assert_eq!(
            applied["grants"][1]["capabilities"],
            json!(["workspace.write"])
        );
    }
}
