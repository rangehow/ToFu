//! Resolve a paired-node registration against its current authenticated offer.
//! The resolved intent uses the existing workspace approval and apply path.

use super::{validate_name, ChangeIntent, NativeShare};
use crate::{
    discovery::RootAccess,
    error::{codes, FabricError, Result},
    registered::{declared_workspace_roots, NativeObservation},
    NodeId, ResourceId,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedWorkspaceRequest {
    pub node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_id: Option<ResourceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub workspace_write: bool,
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub workspace_exec: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedWorkspaceReview {
    pub request: PairedWorkspaceRequest,
    pub node_name: String,
}

impl PairedWorkspaceRequest {
    /// The caller supplies active pairings scoped to the authenticated owner.
    pub fn select_node<'a>(
        &self,
        candidates: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<(&'a str, &'a str)> {
        select_paired_node(&self.node, candidates)
    }
}

pub fn select_paired_node<'a>(
    reference: &str,
    candidates: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(&'a str, &'a str)> {
    let reference = reference.trim();
    let folded = reference.to_lowercase();
    let mut matches = Vec::new();
    for (id, name) in candidates {
        if id == reference {
            return Ok((id, name));
        }
        if name.to_lowercase() == folded {
            matches.push((id, name));
        }
    }
    match matches.as_slice() {
        [node] => Ok(*node),
        [] => Err(FabricError::new(
            codes::UNKNOWN_NODE,
            "Choose an active paired node.",
        )),
        _ => {
            matches.sort_unstable();
            Err(
                FabricError::invalid("Several paired nodes have that name. Choose the node ID.")
                    .with_reasons(matches.into_iter().map(|(id, _)| id)),
            )
        }
    }
}

impl PairedWorkspaceRequest {
    pub fn resolve(
        &self,
        node: &str,
        name: &str,
        credential: &str,
        observation: Option<&NativeObservation>,
        now: f64,
    ) -> Result<(ChangeIntent, PairedWorkspaceReview)> {
        if self.directory.is_some() && self.directory_id.is_some() {
            return Err(FabricError::invalid(
                "Choose a directory name or an advertised directory ID.",
            ));
        }
        let roots = observation
            .and_then(|observation| observation.manifest_for(node, credential))
            .map_or(&[][..], |manifest| declared_workspace_roots(manifest, now));
        if roots.is_empty() {
            return Err(FabricError::new(
                codes::NO_CANDIDATE,
                "The paired node has no current advertised workspace directory.",
            ));
        }
        let reference = self.directory.as_deref();
        let folded = reference.map(str::to_lowercase);
        let exact_path = reference.is_some_and(|path| path.starts_with('/'));
        let matches: Vec<_> = roots
            .iter()
            .filter(|root| {
                if let Some(id) = &self.directory_id {
                    return &root.id == id;
                }
                if exact_path {
                    return Some(root.path.as_str()) == reference;
                }
                folded.as_ref().is_none_or(|directory| {
                    root.name
                        .as_ref()
                        .is_some_and(|name| name.to_lowercase() == *directory)
                })
            })
            .collect();
        let root = match matches.as_slice() {
            [root] => *root,
            _ => {
                let choices = if matches.is_empty() {
                    roots.iter().collect()
                } else {
                    matches
                };
                let mut choices: Vec<_> =
                    choices.into_iter().map(|root| root.path.clone()).collect();
                choices.sort_unstable();
                return Err(FabricError::new(
                    codes::NO_CANDIDATE,
                    "Choose one of this node's advertised workspace directories.",
                )
                .with_reasons(choices));
            }
        };
        if self.workspace_write && root.access != RootAccess::ReadWrite {
            return Err(FabricError::new(
                codes::CAPABILITY_MISSING,
                "The advertised directory is read-only on the paired node.",
            ));
        }
        let workspace_name = self
            .name
            .as_deref()
            .map(validate_name)
            .transpose()
            .map_err(FabricError::invalid)?
            .or_else(|| {
                root.name
                    .as_deref()
                    .and_then(|name| validate_name(name).ok())
            })
            .or_else(|| {
                Path::new(&root.path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| validate_name(name).ok())
            })
            .unwrap_or(root.id.as_str());
        let intent = ChangeIntent::RegisterWorkspace {
            name: workspace_name.to_owned(),
            workspace_root: root.path.clone(),
            workspace_write: self.workspace_write,
            workspace_exec: self.workspace_exec,
            native: Some(NativeShare {
                node_id: NodeId::parse(node)?,
                root_id: root.id.clone(),
                filesystem_id: root.filesystem_id.clone(),
            }),
        };
        intent.preview().map_err(FabricError::invalid)?;
        Ok((
            intent,
            PairedWorkspaceReview {
                request: self.clone(),
                node_name: name.to_owned(),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    fn observation() -> NativeObservation {
        serde_json::from_value(json!({
            "credential_id":"current-pair", "received_at_ms":1000,
            "manifest":{
                "schema":"tofu.node-manifest/v1",
                "protocol":{"bridge_version":1,"features":{"workspace_transfer":1}},
                "node":{"id":"paired","name":"Manifest label","kind":"server","platform":"linux","architecture":"x86_64"},
                "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":1.0,"ttl_seconds":10.0},
                "storage":{"roots":[
                    {"id":"read-root","name":"Reports","path":"/srv/reports","access":"read_only","filesystem_id":"volume"},
                    {"id":"write-root","name":"Scratch","path":"/srv/scratch","access":"read_write","filesystem_id":"volume"}
                ]},
                "models":[],"services":[],"capabilities":[]
            }
        })).unwrap()
    }

    #[test]
    fn derives_the_exact_share_from_current_pairing_evidence_and_preserves_read_only_default() {
        let observed = observation();
        let mut request = PairedWorkspaceRequest {
            node: "build server".into(),
            directory: None,
            directory_id: None,
            name: None,
            workspace_write: false,
            workspace_exec: false,
        };
        assert_eq!(
            request.select_node([("paired", "Build Server")]).unwrap(),
            ("paired", "Build Server")
        );
        let ambiguity = request
            .resolve(
                "paired",
                "Build Server",
                "current-pair",
                Some(&observed),
                2.0,
            )
            .unwrap_err();
        assert_eq!(ambiguity.reasons, ["/srv/reports", "/srv/scratch"]);
        request.directory_id = Some(ResourceId::parse("read-root").unwrap());
        let (by_identity, _) = request
            .resolve(
                "paired",
                "Build Server",
                "current-pair",
                Some(&observed),
                2.0,
            )
            .unwrap();
        assert_eq!(
            by_identity.preview().unwrap()["intent"]["workspace_root"],
            "/srv/reports"
        );
        request.directory = Some("Scratch".into());
        assert!(request
            .resolve(
                "paired",
                "Build Server",
                "current-pair",
                Some(&observed),
                2.0
            )
            .is_err());
        request.directory_id = None;
        let mut aliases = observation();
        aliases.manifest.storage.as_mut().unwrap().roots[0].name = Some("/unadvertised".into());
        request.directory = Some("/unadvertised".into());
        assert!(request
            .resolve(
                "paired",
                "Build Server",
                "current-pair",
                Some(&aliases),
                2.0
            )
            .is_err());
        request.directory = Some("reports".into());
        for (id, credential, now) in [
            ("different-node", "current-pair", 2.0),
            ("paired", "", 2.0),
            ("paired", "new-pair", 2.0),
            ("paired", "current-pair", 12.0),
        ] {
            assert_eq!(
                request
                    .resolve(id, "Build Server", credential, Some(&observed), now)
                    .unwrap_err()
                    .code,
                codes::NO_CANDIDATE
            );
        }
        let (intent, review) = request
            .resolve(
                "paired",
                "Build Server",
                "current-pair",
                Some(&observed),
                2.0,
            )
            .unwrap();
        let preview = intent.preview().unwrap();
        assert_eq!(preview["intent"]["name"], "Reports");
        assert_eq!(preview["intent"]["workspace_root"], "/srv/reports");
        assert_eq!(
            preview["intent"]["native"],
            json!({
                "node_id":"paired", "root_id":"read-root", "filesystem_id":"volume"
            })
        );
        assert_eq!(review.node_name, "Build Server");
        assert!(!serde_json::to_string(&review)
            .unwrap()
            .contains("current-pair"));
        let config = intent.next_config(Map::new(), "").unwrap();
        let workspace = &config["workspaces"][0];
        assert_eq!(
            preview["address"],
            format!(
                "tofu://workspace/{}/files/",
                workspace["id"].as_str().unwrap()
            )
        );
        assert_eq!(workspace["bindings"][0]["mode"], "read_only");
        request.workspace_write = true;
        assert_eq!(
            request
                .resolve(
                    "paired",
                    "Build Server",
                    "current-pair",
                    Some(&observed),
                    2.0
                )
                .unwrap_err()
                .code,
            codes::CAPABILITY_MISSING
        );
    }
}
