//! Compact resource declarations that can become the subject of an owner review.
//! Published identities are separate from runtime access and physical endpoints.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    access::AccessKind, changes::named_service_offers, domain::Inventory,
    network::http_service::address, registered::declared_workspace_roots, NodeId, ResourceId,
    ServiceId,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveredResources {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceOffer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<NamedServiceOffer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceOffer {
    pub node_id: NodeId,
    pub directory_id: ResourceId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedServiceOffer {
    pub id: ServiceId,
    pub address: String,
    pub providers: Vec<ServiceOfferProvider>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceOfferProvider {
    pub node_id: NodeId,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reviewable: bool,
}

impl DiscoveredResources {
    pub fn is_empty(&self) -> bool {
        self.workspaces.is_empty() && self.services.is_empty()
    }

    pub fn filter(&mut self, inventory: &Inventory, query: &str) {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return;
        }
        let names: BTreeMap<_, _> = inventory
            .nodes
            .iter()
            .map(|n| (&n.id, n.name.as_str()))
            .collect();
        let matches = |value: &str| value.to_lowercase().contains(&needle);
        let node_matches =
            |id: &NodeId| matches(id.as_str()) || names.get(id).is_some_and(|name| matches(name));
        self.workspaces.retain(|offer| {
            matches(&offer.name)
                || matches(offer.directory_id.as_str())
                || node_matches(&offer.node_id)
        });
        self.services.retain(|offer| {
            matches(offer.id.as_str())
                || matches(&offer.address)
                || offer
                    .providers
                    .iter()
                    .any(|provider| matches(&provider.protocol) || node_matches(&provider.node_id))
        });
    }
}

pub fn discovered_resources(inventory: &Inventory, now: f64) -> DiscoveredResources {
    let mut workspaces = Vec::new();
    let mut named: BTreeMap<ServiceId, BTreeMap<(NodeId, String), BTreeSet<String>>> =
        BTreeMap::new();
    for node in &inventory.nodes {
        if !node
            .access
            .iter()
            .any(|access| access.kind == AccessKind::Native)
        {
            continue;
        }
        let Some(manifest) = inventory.manifest(&node.id).filter(|m| !m.is_expired(now)) else {
            continue;
        };
        for root in declared_workspace_roots(manifest, now) {
            if node
                .resources
                .iter()
                .any(|resource| resource.id == root.id && resource.workspace_root().is_some())
            {
                continue;
            }
            workspaces.push(WorkspaceOffer {
                node_id: node.id.clone(),
                directory_id: root.id.clone(),
                name: root.name.clone().unwrap_or_else(|| root.id.to_string()),
            });
        }
        for (id, protocol, endpoint) in named_service_offers(manifest, true) {
            named
                .entry(id.clone())
                .or_default()
                .entry((node.id.clone(), protocol.into()))
                .or_default()
                .insert(endpoint);
        }
    }
    let services = named
        .into_iter()
        .map(|(id, providers)| {
            let first = providers
                .values()
                .flatten()
                .next()
                .expect("offer group contains a destination");
            let reviewable = providers
                .values()
                .flatten()
                .all(|endpoint| endpoint == first);
            NamedServiceOffer {
                address: address(&id),
                id,
                providers: providers
                    .into_iter()
                    .map(|((node_id, protocol), endpoints)| ServiceOfferProvider {
                        node_id,
                        protocol,
                        reviewable: !reviewable && endpoints.len() == 1,
                    })
                    .collect(),
                reviewable,
            }
        })
        .collect();
    DiscoveredResources {
        workspaces,
        services,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        changes::{ChangeIntent, NativeShare},
        inventory::NativeNodeProjection,
        registered,
    };
    use serde_json::{json, Map};

    #[test]
    fn groups_current_offers_without_publishing_or_granting_physical_resources() {
        let nodes: Vec<_> = ["build", "archive", "expired"]
            .into_iter()
            .map(|id| NativeNodeProjection {
                node_id: NodeId::parse(id).unwrap(),
                name: format!("{id} node"),
                online: id != "expired",
                labels: Default::default(),
                roots: Vec::new(),
                model_services: Vec::new(),
                compute: Vec::new(),
                tiers: Default::default(),
                read_write: false,
            })
            .collect();
        let manifests = [("build", 92, "http"), ("archive", 90, "tcp"), ("expired", 50, "http")]
            .into_iter().map(|(node, collected, protocol)| {
                let service = if protocol == "http" {
                    json!({"service_id":"reports","target":"http-service:reports:http://private.test/reports","protocol":"http","bridge_kind":"service_relay"})
                } else {
                    json!({"service_id":"reports","target":"tcp-service:reports:tcp://private.test:5432","protocol":"tcp","bridge_kind":"service_relay"})
                };
                let mut second = service.clone();
                second["target"] = json!(if protocol == "http" {
                    "http-service:reports:http://private.test/archive"
                } else {
                    "tcp-service:reports:tcp://private.test:5433"
                });
                serde_json::from_value(json!({
                    "schema":"tofu.node-manifest/v1",
                    "node":{"id":node,"name":node,"kind":"server","platform":"linux","architecture":"x86_64"},
                    "protocol":{"bridge_version":1,"features":{"workspace_transfer":1}},
                    "inventory":{"generation":1,"discovery_state":"complete","discovery_source":"native","collected_at":collected,"ttl_seconds":30},
                    "storage":{"roots":[{"id":"first","name":"Reports","path":"/private/reports","access":"read_only","filesystem_id":"disk"}]},
                    "network":{"exported_services":[service,second,
                        {"service_id":"shared","target":"http-service:shared:http://private.test/shared","protocol":"http","bridge_kind":"service_relay"},
                        {"service_id":"api","target":format!("http-service:api:http://private.test/{node}"),"protocol":"http","bridge_kind":"service_relay"}
                    ]}
                })).unwrap()
            }).collect();
        let cfg = ChangeIntent::RegisterWorkspace {
            name: "Reports".into(),
            workspace_root: "/private/reports".into(),
            workspace_write: false,
            workspace_exec: false,
            native: Some(NativeShare {
                node_id: NodeId::parse("build").unwrap(),
                root_id: ResourceId::parse("first").unwrap(),
                filesystem_id: "disk".into(),
            }),
        }
        .next_config(Map::new(), "")
        .unwrap();
        let inventory = registered::project(&cfg, nodes, manifests, 100.0).unwrap();
        let center = super::super::resource_center(&inventory, 100.0);
        assert!(center.network_resources.is_empty());
        assert!(center.workspaces[0].bindings[0].primary);
        assert!(center.workspaces[0].bindings[0]
            .uri
            .starts_with("tofu://workspace/"));
        let mut discovered = center.discovered;
        let value = serde_json::to_value(&discovered).unwrap();
        assert_eq!(
            value["workspaces"],
            json!([{"node_id":"archive","directory_id":"first","name":"Reports"}])
        );
        assert_eq!(
            value["services"],
            json!([
                {"id":"api","address":"tofu://service/api","providers":[
                    {"node_id":"archive","protocol":"http","reviewable":true}, {"node_id":"build","protocol":"http","reviewable":true}
                ]},
                {"id":"reports","address":"tofu://service/reports","providers":[
                    {"node_id":"archive","protocol":"tcp"}, {"node_id":"build","protocol":"http"}
                ]},
                {"id":"shared","address":"tofu://service/shared","reviewable":true,"providers":[
                    {"node_id":"archive","protocol":"http"}, {"node_id":"build","protocol":"http"}
                ]}
            ])
        );
        assert!(!value.to_string().contains("private"));
        discovered.filter(&inventory, "archive node");
        assert_eq!(discovered.workspaces.len(), 1);
        assert_eq!(discovered.services.len(), 3);
        discovered.filter(&inventory, "undiscovered");
        assert!(discovered.is_empty());
    }
}
