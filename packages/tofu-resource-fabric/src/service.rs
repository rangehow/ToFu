//! Service-level topology for cross-node integration work.
//!
//! A machine map is not enough to debug a multi-service request: the Agent
//! needs to know which service implements an endpoint, which workspace its
//! source lives in, which revision is running, and what depends on it. This
//! module validates that graph and answers impact/revision questions. Service
//! relationships come from owner configuration and registered node reports;
//! nothing scans a network.

use crate::access::Health;
use crate::domain::Inventory;
use crate::error::{codes, FabricError, Result};
use crate::ids::{ServiceId, WorkspaceId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Development,
    Test,
    Production,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceEntry {
    pub id: ServiceId,
    pub node_id: crate::ids::NodeId,
    /// The workspace whose source builds this service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    /// A registered endpoint reference, never a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_ref: Option<String>,
    pub protocol: String,
    pub environment: Environment,
    /// The revision actually running, when the owner reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub health: Health,
    /// Services this one calls.
    #[serde(default)]
    pub dependencies: Vec<ServiceId>,
}

impl ServiceEntry {
    pub fn validate(&self) -> Result<()> {
        if self.protocol.is_empty() || self.protocol.len() > 64 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("service {} protocol must be 1..=64 bytes", self.id),
            ));
        }
        if let Some(endpoint) = &self.endpoint_ref {
            if endpoint.is_empty() || endpoint.len() > 2048 {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("service {} endpoint_ref is invalid", self.id),
                ));
            }
        }
        if let Some(revision) = &self.revision {
            if revision.is_empty() || revision.len() > 256 {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("service {} revision must be 1..=256 bytes", self.id),
                ));
            }
        }
        if self
            .dependencies
            .iter()
            .any(|dependency| dependency == &self.id)
        {
            return Err(FabricError::new(
                codes::INVALID,
                format!("service {} depends on itself", self.id),
            ));
        }
        Ok(())
    }

    /// A service is reachable only when its own endpoint health and its node's
    /// access are both usable. Node liveness alone is not enough.
    pub fn is_reachable(&self, inventory: &Inventory) -> bool {
        if !self.health.is_usable() {
            return false;
        }
        inventory
            .node(&self.node_id)
            .is_some_and(|node| node.is_reachable())
    }
}

pub fn validate_services(services: &[ServiceEntry]) -> Result<()> {
    let mut by_id: BTreeMap<&ServiceId, &ServiceEntry> = BTreeMap::new();
    for service in services {
        service.validate()?;
        if by_id.insert(&service.id, service).is_some() {
            return Err(FabricError::new(
                codes::DUPLICATE,
                format!("duplicate service {}", service.id),
            ));
        }
    }
    for service in services {
        for dependency in &service.dependencies {
            if !by_id.contains_key(dependency) {
                return Err(FabricError::new(
                    codes::UNKNOWN_SERVICE,
                    format!(
                        "service {} depends on unknown service {}",
                        service.id, dependency
                    ),
                ));
            }
        }
    }
    Topology::new(services)?.order()?;
    Ok(())
}

pub struct Topology<'a> {
    services: BTreeMap<&'a ServiceId, &'a ServiceEntry>,
}

impl<'a> Topology<'a> {
    pub fn new(services: &'a [ServiceEntry]) -> Result<Self> {
        let mut by_id = BTreeMap::new();
        for service in services {
            if by_id.insert(&service.id, service).is_some() {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate service {}", service.id),
                ));
            }
        }
        Ok(Self { services: by_id })
    }

    pub fn get(&self, id: &ServiceId) -> Option<&'a ServiceEntry> {
        self.services.get(id).copied()
    }

    /// Dependencies before dependents. Deterministic: ready services are
    /// emitted in identity order.
    pub fn order(&self) -> Result<Vec<&'a ServiceEntry>> {
        let mut indegree: BTreeMap<&ServiceId, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<&ServiceId, Vec<&ServiceId>> = BTreeMap::new();
        for (id, service) in &self.services {
            indegree.entry(id).or_insert(0);
            for dependency in &service.dependencies {
                if !self.services.contains_key(dependency) {
                    return Err(FabricError::new(
                        codes::UNKNOWN_SERVICE,
                        format!("service {id} depends on unknown service {dependency}"),
                    ));
                }
                *indegree.entry(id).or_insert(0) += 1;
                dependents.entry(dependency).or_default().push(id);
            }
        }
        let mut ready: Vec<&ServiceId> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        ready.sort();
        let mut order = Vec::with_capacity(self.services.len());
        while let Some(id) = ready.first().copied() {
            ready.remove(0);
            order.push(self.services[id]);
            if let Some(children) = dependents.get(id) {
                let mut newly_ready = Vec::new();
                for child in children {
                    if let Some(degree) = indegree.get_mut(child) {
                        *degree -= 1;
                        if *degree == 0 {
                            newly_ready.push(*child);
                        }
                    }
                }
                newly_ready.sort();
                ready.extend(newly_ready);
                ready.sort();
            }
        }
        if order.len() != self.services.len() {
            let cycle: Vec<String> = indegree
                .iter()
                .filter(|(_, degree)| **degree > 0)
                .map(|(id, _)| id.to_string())
                .collect();
            return Err(
                FabricError::new(codes::CYCLE, "service dependencies contain a cycle")
                    .with_reasons(cycle),
            );
        }
        Ok(order)
    }

    /// Every service that transitively depends on `failed`, including it.
    pub fn impacted(&self, failed: &ServiceId) -> Result<BTreeSet<ServiceId>> {
        if !self.services.contains_key(failed) {
            return Err(FabricError::new(
                codes::UNKNOWN_SERVICE,
                format!("service {failed} is not registered"),
            ));
        }
        let mut seen = BTreeSet::new();
        seen.insert(failed.clone());
        let mut queue = vec![failed.clone()];
        while let Some(current) = queue.pop() {
            for (id, service) in &self.services {
                if service.dependencies.contains(&current) && seen.insert((*id).clone()) {
                    queue.push((*id).clone());
                }
            }
        }
        Ok(seen)
    }

    pub fn revision_status(&self, id: &ServiceId, source_revision: &str) -> Result<RevisionStatus> {
        let service = self.services.get(id).ok_or_else(|| {
            FabricError::new(
                codes::UNKNOWN_SERVICE,
                format!("service {id} is not registered"),
            )
        })?;
        Ok(match &service.revision {
            None => RevisionStatus::Unknown,
            Some(running) if running == source_revision => RevisionStatus::Matches,
            Some(running) => RevisionStatus::Differs {
                running: running.clone(),
                source: source_revision.to_string(),
            },
        })
    }

    /// Two services can talk only when their declared protocols agree. This is
    /// an exact match, not a compatibility guess; richer compatibility belongs
    /// to the service's own contract.
    pub fn protocol_compatible(&self, left: &ServiceId, right: &ServiceId) -> Result<bool> {
        let left = self.get(left).ok_or_else(|| {
            FabricError::new(codes::UNKNOWN_SERVICE, "left service is not registered")
        })?;
        let right = self.get(right).ok_or_else(|| {
            FabricError::new(codes::UNKNOWN_SERVICE, "right service is not registered")
        })?;
        Ok(left.protocol == right.protocol)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum RevisionStatus {
    Matches,
    Differs { running: String, source: String },
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::NodeId;

    fn service(id: &str, dependencies: &[&str], health: Health) -> ServiceEntry {
        ServiceEntry {
            id: ServiceId::parse(id).unwrap(),
            node_id: NodeId::parse("home").unwrap(),
            workspace_id: None,
            endpoint_ref: None,
            protocol: "http".into(),
            environment: Environment::Development,
            revision: Some("rev-1".into()),
            health,
            dependencies: dependencies
                .iter()
                .map(|dependency| ServiceId::parse(*dependency).unwrap())
                .collect(),
        }
    }

    #[test]
    fn orders_dependencies_before_dependents() {
        let services = vec![
            service("frontend", &["backend"], Health::Healthy),
            service("backend", &["inference"], Health::Healthy),
            service("inference", &[], Health::Healthy),
        ];
        let topology = Topology::new(&services).unwrap();
        let order: Vec<&str> = topology
            .order()
            .unwrap()
            .iter()
            .map(|service| service.id.as_str())
            .collect();
        assert_eq!(order, ["inference", "backend", "frontend"]);
    }

    #[test]
    fn refuses_a_dependency_cycle() {
        let services = vec![
            service("a", &["b"], Health::Healthy),
            service("b", &["a"], Health::Healthy),
        ];
        let error = validate_services(&services).unwrap_err();
        assert_eq!(error.code, codes::CYCLE);
    }

    #[test]
    fn impact_walks_transitive_dependents() {
        let services = vec![
            service("frontend", &["backend"], Health::Healthy),
            service("backend", &["inference"], Health::Healthy),
            service("inference", &[], Health::Healthy),
            service("docs", &[], Health::Healthy),
        ];
        let topology = Topology::new(&services).unwrap();
        let impacted = topology
            .impacted(&ServiceId::parse("inference").unwrap())
            .unwrap();
        let names: Vec<&str> = impacted.iter().map(ServiceId::as_str).collect();
        assert_eq!(names, ["backend", "frontend", "inference"]);
    }

    #[test]
    fn revision_mismatch_is_explicit() {
        let services = vec![service("backend", &[], Health::Healthy)];
        let topology = Topology::new(&services).unwrap();
        let status = topology
            .revision_status(&ServiceId::parse("backend").unwrap(), "rev-2")
            .unwrap();
        assert_eq!(
            status,
            RevisionStatus::Differs {
                running: "rev-1".into(),
                source: "rev-2".into()
            }
        );
    }

    #[test]
    fn a_healthy_service_on_an_offline_node_is_not_reachable() {
        let inventory = crate::test_support::fixture_inventory();
        let mut services = [service("inference", &[], Health::Healthy)];
        assert!(services[0].is_reachable(&inventory));
        services[0].node_id = NodeId::parse("backend-server").unwrap();
        let index = inventory
            .nodes
            .iter()
            .position(|node| node.id.as_str() == "backend-server")
            .unwrap();
        let mut offline = inventory.clone();
        for access in &mut offline.nodes[index].access {
            access.health = Health::Offline;
        }
        assert!(!services[0].is_reachable(&offline));
    }
}
