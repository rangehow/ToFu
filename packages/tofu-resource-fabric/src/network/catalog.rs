//! Logical addresses and reviewed uses for the resource directory and chat.
//! Physical endpoints stay with their grants. Route evidence is observational.

use super::{
    http_service::{self, HttpService},
    public_page::{PublicWebScope, PublicWebShare},
    tcp_service::{self, TcpService},
    DataClassification, NetworkServiceExport, NetworkTopology, ReachabilityState,
};
use crate::{changes::DelegatedPublicWebGrant, domain::Inventory, NodeId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkResourceKind {
    PublicPage,
    PublicSite,
    Service,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkResourceAccess {
    HomeWebRead,
    PairedWebRead,
    HomeCommandTcp,
    PairedTcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkResourceProvider {
    pub node_id: NodeId,
    pub protocol: String,
    pub online: bool,
    pub reachability: ReachabilityState,
    pub access: BTreeSet<NetworkResourceAccess>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkResource {
    pub id: String,
    pub address: String,
    pub name: String,
    pub kind: NetworkResourceKind,
    pub access: BTreeSet<NetworkResourceAccess>,
    pub follows_delegation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<NetworkResourceProvider>,
}

struct CatalogEntry {
    resource: NetworkResource,
    providers: BTreeMap<(NodeId, String), NetworkResourceProvider>,
}

impl CatalogEntry {
    fn new(resource: NetworkResource) -> Self {
        Self {
            resource,
            providers: BTreeMap::new(),
        }
    }
}

impl NetworkResource {
    fn public(share: &PublicWebShare, follows_delegation: bool) -> Self {
        let address = share.page().target().to_owned();
        Self {
            id: share.target().into(),
            name: address.clone(),
            address,
            kind: match share.scope() {
                PublicWebScope::Page => NetworkResourceKind::PublicPage,
                PublicWebScope::Site => NetworkResourceKind::PublicSite,
            },
            access: BTreeSet::new(),
            follows_delegation,
            providers: Vec::new(),
        }
    }

    fn service(id: &crate::ServiceId) -> Self {
        Self {
            id: id.to_string(),
            address: http_service::address(id),
            name: id.to_string(),
            kind: NetworkResourceKind::Service,
            access: BTreeSet::new(),
            follows_delegation: false,
            providers: Vec::new(),
        }
    }
}

fn approved_resource(
    export: &NetworkServiceExport,
    home: &NodeId,
    now: f64,
) -> Option<NetworkResource> {
    use NetworkResourceAccess::*;
    if !export.is_standing_export(home, now) {
        return None;
    }
    let paired =
        export.allowed_consumers.is_empty() || export.allowed_consumers.iter().any(|id| id != home);
    let (mut resource, home_access, paired_access) = if let Some(service) =
        TcpService::from_export(export)
    {
        if !export
            .data_policy
            .permits(DataClassification::Internal, true)
        {
            return None;
        }
        (
            NetworkResource::service(service.id()),
            tcp_service::allows_consumer(export, home, home).then_some(HomeCommandTcp),
            paired.then_some(PairedTcp),
        )
    } else {
        let (resource, classification) = if let Some(service) = HttpService::from_export(export) {
            (
                NetworkResource::service(service.id()),
                DataClassification::Internal,
            )
        } else {
            let share = PublicWebShare::from_target(&export.target)
                .filter(|share| share.matches_export(export))?;
            (
                NetworkResource::public(&share, false),
                DataClassification::Public,
            )
        };
        if !export.data_policy.permits(classification, false) {
            return None;
        }
        (
            resource,
            export.allows_consumer(home).then_some(HomeWebRead),
            paired.then_some(PairedWebRead),
        )
    };
    resource.access.extend(home_access);
    resource.access.extend(paired_access);
    (!resource.access.is_empty()).then_some(resource)
}

/// With no topology, return registration identities and audiences for callers
/// that need lookup without observing live routes.
pub fn network_resources(
    inventory: &Inventory,
    delegated: &[DelegatedPublicWebGrant],
    topology: Option<&NetworkTopology>,
    now: f64,
) -> Vec<NetworkResource> {
    use NetworkResourceAccess::{HomeWebRead, PairedWebRead};
    let mut resources = BTreeMap::new();
    for grant in delegated {
        let Some(share) = PublicWebShare::from_target(&grant.target) else {
            continue;
        };
        let mut resource = NetworkResource::public(&share, true);
        resource.access.insert(HomeWebRead);
        if grant.paired_nodes {
            resource.access.insert(PairedWebRead);
        }
        resources.insert(
            (resource.kind, resource.address.clone()),
            CatalogEntry::new(resource),
        );
    }
    for export in &inventory.network_exports {
        let Some(mut resource) = approved_resource(export, &inventory.home.node_id, now) else {
            continue;
        };
        let resource_access = std::mem::take(&mut resource.access);
        let entry = resources
            .entry((resource.kind, resource.address.clone()))
            .or_insert_with(|| CatalogEntry::new(resource));
        entry
            .resource
            .access
            .extend(resource_access.iter().copied());
        if let Some(topology) = topology {
            let site = PublicWebShare::from_target(&export.target)
                .filter(|share| share.uses_site_provider(export))
                .and_then(|share| {
                    PublicWebShare::for_request(share.page().clone(), PublicWebScope::Site)
                });
            let state = topology.provider_state(
                &export.provider_node_id,
                site.as_ref()
                    .map_or(export.target.as_str(), PublicWebShare::target),
                &export.target,
                now,
            );
            let key = (export.provider_node_id.clone(), export.protocol.clone());
            if let Some(provider) = entry.providers.get_mut(&key) {
                provider.access.extend(resource_access);
                if evidence_rank(state) < evidence_rank(provider.reachability) {
                    provider.reachability = state;
                }
            } else {
                entry.providers.insert(
                    key,
                    NetworkResourceProvider {
                        node_id: export.provider_node_id.clone(),
                        protocol: export.protocol.clone(),
                        online: topology.is_node_online(&export.provider_node_id),
                        reachability: state,
                        access: resource_access,
                    },
                );
            }
        }
    }
    resources
        .into_values()
        .map(|mut entry| {
            entry.resource.providers = entry.providers.into_values().collect();
            entry.resource
        })
        .collect()
}

fn evidence_rank(state: ReachabilityState) -> u8 {
    match state {
        ReachabilityState::Reachable => 0,
        ReachabilityState::Degraded => 1,
        ReachabilityState::Unknown | ReachabilityState::Stale => 2,
        ReachabilityState::AuthRequired
        | ReachabilityState::PolicyDenied
        | ReachabilityState::Unavailable => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        changes, registered,
        test_support::{fixture_inventory, now},
        ServiceId,
    };
    use NetworkResourceAccess::*;

    #[test]
    fn groups_by_logical_address_without_merging_scope_or_provider_permissions() {
        let mut inventory = fixture_inventory();
        let home = inventory.home.node_id.clone();
        let provider = NodeId::parse("backend-server").unwrap();
        let public_url = "https://docs.example.test/";
        let page = PublicWebShare::parse(public_url, PublicWebScope::Page).unwrap();
        let site = PublicWebShare::parse(public_url, PublicWebScope::Site).unwrap();
        let id = ServiceId::parse("reports").unwrap();
        let http = HttpService::parse(&id, "http://private.example.test/reports").unwrap();
        let tcp = TcpService::parse(&id, "tcp://private.example.test:4321").unwrap();

        let config =
            changes::share_public_web(Default::default(), &page, &home, [provider.clone()], false)
                .unwrap();
        let config =
            changes::share_public_web_following_delegation(config, &site, &home, [], true).unwrap();
        let config =
            changes::share_http_service(config, &http, &home, [provider.clone()], false).unwrap();
        let config = changes::share_tcp_service(
            config,
            &tcp,
            &home,
            [provider],
            tcp_service::Audience::PairedNodes,
        )
        .unwrap();
        inventory.network_exports = registered::config_list(&config, "network_exports").unwrap();
        inventory
            .network_exports
            .iter_mut()
            .find(|export| export.target == page.target())
            .unwrap()
            .revoked = true;

        let delegated = changes::delegated_public_web(&config).unwrap();
        let topology = NetworkTopology::build(&inventory, now()).unwrap();
        let assets = network_resources(&inventory, &delegated, Some(&topology), now());
        let [site_asset, service] = assets.as_slice() else {
            panic!("the catalog showed an unexpected resource: {assets:?}");
        };
        assert_eq!(site_asset.kind, NetworkResourceKind::PublicSite);
        assert_eq!(site_asset.address, public_url);
        assert!(site_asset.follows_delegation && site_asset.providers.is_empty());
        assert_eq!(
            site_asset.access,
            BTreeSet::from([HomeWebRead, PairedWebRead])
        );
        assert_eq!(service.address, "tofu://service/reports");
        assert_eq!(service.access, BTreeSet::from([HomeWebRead, PairedTcp]));
        assert_eq!(service.providers.len(), 2);
        assert_eq!(service.providers[0].protocol, "http");
        assert_eq!(service.providers[0].access, BTreeSet::from([HomeWebRead]));
        assert_eq!(service.providers[1].protocol, "tcp");
        assert_eq!(service.providers[1].access, BTreeSet::from([PairedTcp]));
        assert!(!serde_json::to_string(&assets)
            .unwrap()
            .contains("private.example.test"));

        inventory.network_exports = registered::config_list(&config, "network_exports").unwrap();
        let lookup = network_resources(&inventory, &delegated, None, now());
        let [page_asset, site_asset, _] = lookup.as_slice() else {
            panic!("{lookup:?}");
        };
        assert_eq!(page_asset.kind, NetworkResourceKind::PublicPage);
        assert_eq!(page_asset.address, site_asset.address);
        assert_ne!(page_asset.id, site_asset.id);
        assert_eq!(page_asset.access, BTreeSet::from([HomeWebRead]));
        assert!(!page_asset.follows_delegation);
    }
}
