//! Bidirectional network service exports and task-scoped egress grants
//! (`tofu.network-service-export/v1`).
//!
//! Enforces:
//! - `P_effective = P_home ∩ P_node ∩ P_resource ∩ P_task`
//! - Single-hop sharing (`max_hops == 1`): A -> B and B -> C never implies A -> C
//! - Home isolation: multi-Home attachment never cascades recursively
//! - Data residency: restricted/internal source never leaves through an export
//!   whose `DataPolicy` forbids it
//! - Task settlement: cancelling or finishing a task immediately settles its
//!   task-scoped grants so they can never be reused

use crate::capability::BidirectionalPermission;
use crate::error::{codes, FabricError, Result};
use crate::ids::{GrantId, NodeId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeKind {
    ServiceRelay,
    TaskScopedEgress,
    NetworkGateway,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClassification {
    Public,
    Internal,
    Restricted,
}

impl DataClassification {
    fn rank(self) -> u8 {
        match self {
            Self::Public => 0,
            Self::Internal => 1,
            Self::Restricted => 2,
        }
    }

    pub fn permitted_by(self, max_allowed: Self) -> bool {
        self.rank() <= max_allowed.rank()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataPolicy {
    pub allow_source_egress: bool,
    pub max_classification: DataClassification,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_environments: BTreeSet<String>,
}

impl Default for DataPolicy {
    fn default() -> Self {
        Self {
            allow_source_egress: false,
            max_classification: DataClassification::Public,
            allowed_environments: BTreeSet::new(),
        }
    }
}

impl DataPolicy {
    pub fn permits(
        &self,
        classification: DataClassification,
        requires_source_egress: bool,
    ) -> bool {
        if requires_source_egress && !self.allow_source_egress {
            return false;
        }
        classification.permitted_by(self.max_classification)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkServiceExport {
    pub id: String,
    pub provider_node_id: NodeId,
    /// The Home that authorized this export. An export belonging to another
    /// Home is never recursively usable here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_home_id: Option<NodeId>,
    pub bridge_kind: BridgeKind,
    pub target: String,
    pub service_scope: String,
    pub protocol: String,
    pub home_allowed: bool,
    pub node_exported: bool,
    pub resource_allowed: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_consumers: BTreeSet<NodeId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_task_scopes: BTreeSet<String>,
    /// Phase 1 enforces explicit single-hop sharing only (`max_hops == 1`).
    pub max_hops: u8,
    pub data_policy: DataPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub revoked: bool,
}

impl NetworkServiceExport {
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty() || self.id.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                "network export id must be 1..=128 bytes",
            ));
        }
        if self.target.is_empty() || self.target.len() > 512 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("network export {} target must be 1..=512 bytes", self.id),
            ));
        }
        if self.service_scope.is_empty() || self.service_scope.len() > 256 {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "network export {} service_scope must be 1..=256 bytes",
                    self.id
                ),
            ));
        }
        if self.protocol.is_empty() || self.protocol.len() > 64 {
            return Err(FabricError::new(
                codes::INVALID,
                format!("network export {} protocol must be 1..=64 bytes", self.id),
            ));
        }
        if self.max_hops != 1 {
            return Err(FabricError::new(
                codes::TRANSITIVE_DENIED,
                format!(
                    "network export {} max_hops={} is rejected; single-hop sharing (max_hops=1) only",
                    self.id, self.max_hops
                ),
            ));
        }
        if let Some(exp) = self.expires_at {
            if !exp.is_finite() || exp < 0.0 {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("network export {} has invalid expires_at", self.id),
                ));
            }
        }
        Ok(())
    }

    pub fn is_active(&self, now: f64) -> bool {
        !self.revoked && self.expires_at.is_none_or(|expiry| expiry > now)
    }

    pub fn belongs_to_home(&self, home_id: &NodeId) -> bool {
        self.owner_home_id
            .as_ref()
            .is_none_or(|owner| owner == home_id)
    }

    pub(crate) fn is_standing_export(&self, home: &NodeId, now: f64) -> bool {
        self.is_active(now)
            && self.belongs_to_home(home)
            && self.home_allowed
            && self.node_exported
            && self.resource_allowed
            && self.allows_task_scope(None)
            && self.data_policy.allowed_environments.is_empty()
    }

    pub fn allows_consumer(&self, consumer: &NodeId) -> bool {
        self.allowed_consumers.is_empty() || self.allowed_consumers.contains(consumer)
    }

    pub fn allows_task_scope(&self, task_scope: Option<&str>) -> bool {
        if self.allowed_task_scopes.is_empty() {
            return true;
        }
        task_scope.is_some_and(|scope| self.allowed_task_scopes.contains(scope))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskNetworkGrant {
    pub id: GrantId,
    pub task_id: String,
    pub export_id: String,
    pub consumer_node_id: NodeId,
    pub provider_node_id: NodeId,
    pub target: String,
    pub bridge_kind: BridgeKind,
    pub granted_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_reason: Option<String>,
    pub data_policy: DataPolicy,
}

impl TaskNetworkGrant {
    pub fn validate(&self) -> Result<()> {
        if self.task_id.is_empty() || self.task_id.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                "task network grant task_id must be 1..=128 bytes",
            ));
        }
        if self.export_id.is_empty() || self.export_id.len() > 128 {
            return Err(FabricError::new(
                codes::INVALID,
                "task network grant export_id must be 1..=128 bytes",
            ));
        }
        if !self.granted_at.is_finite() || self.granted_at < 0.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "task network grant granted_at must be finite and non-negative",
            ));
        }
        if let Some(exp) = self.expires_at {
            if !exp.is_finite() || exp < 0.0 {
                return Err(FabricError::new(
                    codes::INVALID,
                    "task network grant expires_at must be finite and non-negative",
                ));
            }
        }
        Ok(())
    }

    pub fn is_active(&self, now: f64) -> bool {
        !self.revoked && !self.settled && self.expires_at.is_none_or(|expiry| expiry > now)
    }

    pub fn settle(&mut self, reason: impl Into<String>) {
        self.settled = true;
        self.revoked = true;
        self.settled_reason = Some(reason.into());
    }
}

/// Evaluate `P_effective = P_home ∩ P_node ∩ P_resource ∩ P_task` for one export.
pub fn evaluate_export_permission(
    export: &NetworkServiceExport,
    home_id: &NodeId,
    consumer_node_id: &NodeId,
    task_id: Option<&str>,
    task_scope: Option<&str>,
    task_grants: &[TaskNetworkGrant],
    now: f64,
) -> (BidirectionalPermission, Option<GrantId>) {
    let active = export.is_active(now);
    let same_home = export.belongs_to_home(home_id);
    let home_allowed = export.home_allowed && active && same_home;
    let node_exported = export.node_exported && active;
    let consumer_allowed = if export.service_scope == super::tcp_service::FEATURE {
        super::tcp_service::allows_consumer(export, consumer_node_id, home_id)
    } else {
        export.allows_consumer(consumer_node_id)
    };
    let resource_allowed =
        export.resource_allowed && consumer_allowed && export.allows_task_scope(task_scope);

    // Task-scoped egress REQUIRES an explicit active TaskNetworkGrant for the task.
    // Service relay and network gateway honor an explicit task grant if present,
    // or require task_scope authorization when no task_id is bound; if a task_id IS
    // provided and has a settled/revoked grant for this export, fail closed!
    let mut matched_grant: Option<GrantId> = None;
    let task_authorized = match export.bridge_kind {
        BridgeKind::TaskScopedEgress => {
            if let Some(tid) = task_id {
                if let Some(grant) = task_grants.iter().find(|g| {
                    g.task_id == tid
                        && g.export_id == export.id
                        && &g.consumer_node_id == consumer_node_id
                        && g.provider_node_id == export.provider_node_id
                        && g.is_active(now)
                }) {
                    matched_grant = Some(grant.id.clone());
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        BridgeKind::ServiceRelay | BridgeKind::NetworkGateway => {
            if let Some(tid) = task_id {
                let matching: Vec<&TaskNetworkGrant> = task_grants
                    .iter()
                    .filter(|g| {
                        g.task_id == tid
                            && g.export_id == export.id
                            && &g.consumer_node_id == consumer_node_id
                    })
                    .collect();
                if matching.is_empty() {
                    export.allows_task_scope(task_scope)
                } else if let Some(active_grant) = matching.into_iter().find(|g| g.is_active(now)) {
                    matched_grant = Some(active_grant.id.clone());
                    true
                } else {
                    // Grant existed for this task and was revoked/settled/expired -> deny!
                    false
                }
            } else {
                export.allows_task_scope(task_scope)
            }
        }
    };

    let mut perm = BidirectionalPermission::evaluate(
        home_allowed,
        node_exported,
        resource_allowed,
        task_authorized,
    );
    if !same_home {
        perm.reasons.push(format!(
            "export {} belongs to another Home (recursive multi-Home sharing denied)",
            export.id
        ));
    }
    if !active {
        perm.reasons
            .push(format!("export {} is revoked or expired", export.id));
    }
    (perm, matched_grant)
}

/// Settle (revoke and finalize) every task-scoped network grant belonging to `task_id`.
///
/// Called when a task finishes or is cancelled so no residual network authority leaks.
pub fn settle_task_grants(
    grants: &mut [TaskNetworkGrant],
    task_id: &str,
    reason: &str,
) -> Vec<GrantId> {
    let mut settled_ids = Vec::new();
    for grant in grants.iter_mut() {
        if grant.task_id == task_id && (!grant.settled || !grant.revoked) {
            grant.settle(reason);
            settled_ids.push(grant.id.clone());
        }
    }
    settled_ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_export() -> NetworkServiceExport {
        NetworkServiceExport {
            id: "exp-github".into(),
            provider_node_id: NodeId::parse("overseas-b").unwrap(),
            owner_home_id: Some(NodeId::parse("home-a").unwrap()),
            bridge_kind: BridgeKind::TaskScopedEgress,
            target: "registered:github".into(),
            service_scope: "repo.read".into(),
            protocol: "https".into(),
            home_allowed: true,
            node_exported: true,
            resource_allowed: true,
            allowed_consumers: BTreeSet::from([NodeId::parse("gpu-c").unwrap()]),
            allowed_task_scopes: BTreeSet::new(),
            max_hops: 1,
            data_policy: DataPolicy {
                allow_source_egress: false,
                max_classification: DataClassification::Public,
                allowed_environments: BTreeSet::new(),
            },
            expires_at: None,
            revoked: false,
        }
    }

    #[test]
    fn multi_home_export_is_never_recursively_shared() {
        let export = sample_export();
        let (perm, _) = evaluate_export_permission(
            &export,
            &NodeId::parse("home-other").unwrap(),
            &NodeId::parse("gpu-c").unwrap(),
            Some("task-1"),
            None,
            &[],
            1000.0,
        );
        assert!(!perm.effective);
        assert!(!perm.home_allowed);
    }

    #[test]
    fn cancelling_task_settles_its_network_grants() {
        let mut grants = vec![TaskNetworkGrant {
            id: GrantId::parse("tg-1").unwrap(),
            task_id: "task-42".into(),
            export_id: "exp-github".into(),
            consumer_node_id: NodeId::parse("gpu-c").unwrap(),
            provider_node_id: NodeId::parse("overseas-b").unwrap(),
            target: "registered:github".into(),
            bridge_kind: BridgeKind::TaskScopedEgress,
            granted_at: 900.0,
            expires_at: Some(1500.0),
            revoked: false,
            settled: false,
            settled_reason: None,
            data_policy: DataPolicy::default(),
        }];
        let settled = settle_task_grants(&mut grants, "task-42", "task_cancelled");
        assert_eq!(settled.len(), 1);
        assert!(!grants[0].is_active(1000.0));
        let export = sample_export();
        let (perm, _) = evaluate_export_permission(
            &export,
            &NodeId::parse("home-a").unwrap(),
            &NodeId::parse("gpu-c").unwrap(),
            Some("task-42"),
            None,
            &grants,
            1000.0,
        );
        assert!(!perm.effective);
        assert!(!perm.task_authorized);
    }
}
