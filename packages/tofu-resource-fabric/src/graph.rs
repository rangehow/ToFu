//! A small execution DAG for cross-node plans.
//!
//! This is a planning value object, not a second durable task authority. The
//! existing task engine owns the live Turn; a plan records which steps can run
//! in parallel, which node each step was placed on, and what a failed or
//! offline node blocks. Independent steps keep running.

use crate::domain::Inventory;
use crate::error::{codes, FabricError, Result};
use crate::ids::{NodeId, ResourceId, StepId};
use crate::placement::{place, PlacementDecision, PlacementRequest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum StepStatus {
    #[default]
    Pending,
    Running,
    Succeeded,
    Failed,
    Blocked,
}

impl StepStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Blocked)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: StepId,
    #[serde(default)]
    pub depends_on: Vec<StepId>,
    pub request: PlacementRequest,
    #[serde(default)]
    pub status: StepStatus,
    /// Filled by `annotate`: where this step actually runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_node: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_resource: Option<ResourceId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPlan {
    pub steps: Vec<PlanStep>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepPlacement {
    pub step: StepId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<PlacementDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<FabricError>,
}

impl ExecutionPlan {
    pub fn validate(&self) -> Result<()> {
        if self.steps.is_empty() {
            return Err(FabricError::new(codes::INVALID_PLAN, "plan has no steps"));
        }
        let mut by_id: BTreeMap<&StepId, &PlanStep> = BTreeMap::new();
        for step in &self.steps {
            step.request.validate()?;
            if by_id.insert(&step.id, step).is_some() {
                return Err(FabricError::new(
                    codes::DUPLICATE,
                    format!("duplicate step {}", step.id),
                ));
            }
        }
        for step in &self.steps {
            for dependency in &step.depends_on {
                if dependency == &step.id {
                    return Err(FabricError::new(
                        codes::INVALID_PLAN,
                        format!("step {} depends on itself", step.id),
                    ));
                }
                if !by_id.contains_key(dependency) {
                    return Err(FabricError::new(
                        codes::UNKNOWN_STEP,
                        format!("step {} depends on unknown step {}", step.id, dependency),
                    ));
                }
            }
        }
        self.order()?;
        Ok(())
    }

    pub fn step(&self, id: &StepId) -> Option<&PlanStep> {
        self.steps.iter().find(|step| &step.id == id)
    }

    fn step_mut(&mut self, id: &StepId) -> Option<&mut PlanStep> {
        self.steps.iter_mut().find(|step| &step.id == id)
    }

    /// Topological order, deterministic by step id among ready nodes.
    pub fn order(&self) -> Result<Vec<&StepId>> {
        let mut indegree: BTreeMap<&StepId, usize> = BTreeMap::new();
        let mut children: BTreeMap<&StepId, Vec<&StepId>> = BTreeMap::new();
        for step in &self.steps {
            indegree.entry(&step.id).or_insert(0);
        }
        for step in &self.steps {
            for dependency in &step.depends_on {
                if !indegree.contains_key(dependency) {
                    return Err(FabricError::new(
                        codes::UNKNOWN_STEP,
                        format!("step {} depends on unknown step {}", step.id, dependency),
                    ));
                }
                *indegree.entry(&step.id).or_insert(0) += 1;
                children.entry(dependency).or_default().push(&step.id);
            }
        }
        let mut ready: Vec<&StepId> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(id, _)| *id)
            .collect();
        ready.sort();
        let mut order = Vec::with_capacity(self.steps.len());
        while let Some(id) = ready.first().copied() {
            ready.remove(0);
            order.push(id);
            if let Some(next) = children.get(id) {
                let mut unlocked = Vec::new();
                for child in next {
                    if let Some(degree) = indegree.get_mut(child) {
                        *degree -= 1;
                        if *degree == 0 {
                            unlocked.push(*child);
                        }
                    }
                }
                unlocked.sort();
                ready.extend(unlocked);
                ready.sort();
            }
        }
        if order.len() != self.steps.len() {
            let cycle: Vec<String> = indegree
                .iter()
                .filter(|(_, degree)| **degree > 0)
                .map(|(id, _)| id.to_string())
                .collect();
            return Err(
                FabricError::new(codes::CYCLE, "plan dependencies contain a cycle")
                    .with_reasons(cycle),
            );
        }
        Ok(order)
    }

    /// Steps whose dependencies have all succeeded and which have not started.
    pub fn ready(&self) -> Vec<&StepId> {
        let succeeded: BTreeSet<&StepId> = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Succeeded)
            .map(|step| &step.id)
            .collect();
        let mut ready: Vec<&StepId> = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Pending)
            .filter(|step| {
                step.depends_on
                    .iter()
                    .all(|dependency| succeeded.contains(dependency))
            })
            .map(|step| &step.id)
            .collect();
        ready.sort();
        ready
    }

    /// Independent steps that may run concurrently, in topological layers.
    pub fn parallel_groups(&self) -> Result<Vec<Vec<&StepId>>> {
        let mut remaining: BTreeSet<&StepId> = self
            .steps
            .iter()
            .filter(|step| step.status.is_active())
            .map(|step| &step.id)
            .collect();
        let mut completed: BTreeSet<&StepId> = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Succeeded)
            .map(|step| &step.id)
            .collect();
        let mut groups = Vec::new();
        while !remaining.is_empty() {
            let group: Vec<&StepId> = remaining
                .iter()
                .copied()
                .filter(|id| {
                    self.step(id).is_some_and(|step| {
                        step.depends_on.iter().all(|dep| completed.contains(dep))
                    })
                })
                .collect();
            if group.is_empty() {
                return Err(FabricError::new(
                    codes::CYCLE,
                    "active steps cannot be ordered",
                ));
            }
            for id in &group {
                remaining.remove(id);
                completed.insert(id);
            }
            groups.push(group);
        }
        Ok(groups)
    }

    pub fn set_status(&mut self, id: &StepId, status: StepStatus) -> Result<()> {
        let step = self.step_mut(id).ok_or_else(|| {
            FabricError::new(codes::UNKNOWN_STEP, format!("step {id} is not registered"))
        })?;
        let allowed = matches!(
            (step.status, status),
            (StepStatus::Pending, StepStatus::Running)
                | (StepStatus::Pending, StepStatus::Succeeded)
                | (StepStatus::Pending, StepStatus::Failed)
                | (StepStatus::Pending, StepStatus::Blocked)
                | (StepStatus::Running, StepStatus::Succeeded)
                | (StepStatus::Running, StepStatus::Failed)
                | (StepStatus::Blocked, StepStatus::Pending)
                | (StepStatus::Failed, StepStatus::Pending)
        );
        if !allowed {
            return Err(FabricError::new(
                codes::INVALID_PLAN,
                format!("step {id} cannot move from {:?} to {status:?}", step.status),
            ));
        }
        step.status = status;
        Ok(())
    }

    /// Record success or failure. A failure blocks every transitive dependent;
    /// independent branches keep their status and may still run.
    pub fn apply_outcome(&mut self, id: &StepId, succeeded: bool) -> Result<Vec<StepId>> {
        if self.step(id).is_none() {
            return Err(FabricError::new(
                codes::UNKNOWN_STEP,
                format!("step {id} is not registered"),
            ));
        }
        self.set_status(
            id,
            if succeeded {
                StepStatus::Succeeded
            } else {
                StepStatus::Failed
            },
        )?;
        if succeeded {
            return Ok(Vec::new());
        }
        let mut blocked = Vec::new();
        let mut queue = vec![id.clone()];
        while let Some(current) = queue.pop() {
            for step in &self.steps {
                if step.depends_on.contains(&current)
                    && step.status == StepStatus::Pending
                    && !blocked.contains(&step.id)
                {
                    blocked.push(step.id.clone());
                    queue.push(step.id.clone());
                }
            }
        }
        for step_id in &blocked {
            if let Some(step) = self.step_mut(step_id) {
                step.status = StepStatus::Blocked;
            }
        }
        blocked.sort();
        Ok(blocked)
    }

    /// Place every pending step and record the real node on the step.
    pub fn annotate(&mut self, inventory: &Inventory, now: f64) -> Vec<StepPlacement> {
        let mut out = Vec::new();
        let ids: Vec<StepId> = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Pending)
            .map(|step| step.id.clone())
            .collect();
        for id in ids {
            let request = self
                .step(&id)
                .expect("id came from the plan")
                .request
                .clone();
            match place(inventory, &request, now) {
                Ok(decision) => {
                    if let Some(step) = self.step_mut(&id) {
                        step.assigned_node = Some(decision.node_id.clone());
                        step.assigned_resource = Some(decision.resource_id.clone());
                    }
                    out.push(StepPlacement {
                        step: id,
                        decision: Some(decision),
                        error: None,
                    });
                }
                Err(error) => out.push(StepPlacement {
                    step: id,
                    decision: None,
                    error: Some(error),
                }),
            }
        }
        out
    }

    /// A node went offline: block exactly the steps placed there. A write or
    /// execution step is never reassigned; it waits for the same node.
    pub fn node_unavailable(&mut self, node: &NodeId) -> Vec<StepId> {
        let mut blocked = Vec::new();
        for step in &mut self.steps {
            if step.status == StepStatus::Pending && step.assigned_node.as_ref() == Some(node) {
                step.status = StepStatus::Blocked;
                blocked.push(step.id.clone());
            }
        }
        blocked
    }

    /// After a reconnect, blocked steps on that node return to pending only if
    /// their dependencies still succeeded.
    pub fn node_available(&mut self, node: &NodeId) -> Vec<StepId> {
        let succeeded: BTreeSet<StepId> = self
            .steps
            .iter()
            .filter(|step| step.status == StepStatus::Succeeded)
            .map(|step| step.id.clone())
            .collect();
        let mut resumed = Vec::new();
        for step in &mut self.steps {
            if step.status == StepStatus::Blocked
                && step.assigned_node.as_ref() == Some(node)
                && step.depends_on.iter().all(|dep| succeeded.contains(dep))
            {
                step.status = StepStatus::Pending;
                resumed.push(step.id.clone());
            }
        }
        resumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{OperationKind, PlacementPolicy};
    use crate::test_support::{fixture_inventory, now};
    use std::collections::BTreeSet;

    fn step(id: &str, depends_on: &[&str], operation: OperationKind, path: &str) -> PlanStep {
        PlanStep {
            id: StepId::parse(id).unwrap(),
            depends_on: depends_on
                .iter()
                .map(|id| StepId::parse(*id).unwrap())
                .collect(),
            request: PlacementRequest {
                policy: PlacementPolicy::default(),
                operation,
                required_capabilities: BTreeSet::new(),
                workspace_id: Some(crate::ids::WorkspaceId::parse("myproject").unwrap()),
                path: Some(path.into()),
                resource_id: None,
                preferred_nodes: Vec::new(),
                required_labels: BTreeSet::new(),
                signals: std::collections::BTreeMap::new(),
            },
            status: StepStatus::Pending,
            assigned_node: None,
            assigned_resource: None,
        }
    }

    fn plan() -> ExecutionPlan {
        ExecutionPlan {
            steps: vec![
                step(
                    "read-frontend",
                    &[],
                    OperationKind::Read,
                    "frontend/src/api.ts",
                ),
                step(
                    "read-backend",
                    &[],
                    OperationKind::Read,
                    "backend/src/main.py",
                ),
                step(
                    "patch-frontend",
                    &["read-frontend"],
                    OperationKind::Write,
                    "frontend/src/api.ts",
                ),
                step(
                    "test",
                    &["patch-frontend", "read-backend"],
                    OperationKind::Execute,
                    "frontend/tests",
                ),
            ],
        }
    }

    #[test]
    fn independent_reads_share_a_parallel_group() {
        let plan = plan();
        plan.validate().unwrap();
        let groups = plan.parallel_groups().unwrap();
        let names: Vec<Vec<&str>> = groups
            .iter()
            .map(|group| group.iter().map(|id| id.as_str()).collect())
            .collect();
        assert_eq!(names[0], ["read-backend", "read-frontend"]);
        assert_eq!(names[1], ["patch-frontend"]);
        assert_eq!(names[2], ["test"]);
    }

    #[test]
    fn a_failure_blocks_dependents_but_not_an_independent_branch() {
        let mut plan = plan();
        let blocked = plan
            .apply_outcome(&StepId::parse("read-backend").unwrap(), false)
            .unwrap();
        assert_eq!(blocked, vec![StepId::parse("test").unwrap()]);
        let frontend = plan.step(&StepId::parse("read-frontend").unwrap()).unwrap();
        assert_eq!(frontend.status, StepStatus::Pending);
        assert!(plan.ready().iter().any(|id| id.as_str() == "read-frontend"));
    }

    #[test]
    fn a_cycle_is_refused() {
        let mut plan = plan();
        plan.steps[0]
            .depends_on
            .push(StepId::parse("test").unwrap());
        let error = plan.validate().unwrap_err();
        assert_eq!(error.code, codes::CYCLE);
    }

    #[test]
    fn placement_names_the_real_execution_node() {
        let inventory = fixture_inventory();
        let mut plan = plan();
        let placements = plan.annotate(&inventory, now());
        assert_eq!(placements.len(), 4);
        let backend = placements
            .iter()
            .find(|placement| placement.step.as_str() == "read-backend")
            .unwrap();
        assert_eq!(
            backend.decision.as_ref().unwrap().node_id.as_str(),
            "backend-server"
        );
        let frontend = placements
            .iter()
            .find(|placement| placement.step.as_str() == "patch-frontend")
            .unwrap();
        assert_eq!(
            frontend.decision.as_ref().unwrap().node_id.as_str(),
            "frontend-server"
        );
    }

    #[test]
    fn an_offline_node_blocks_only_its_steps() {
        let inventory = fixture_inventory();
        let mut plan = plan();
        plan.annotate(&inventory, now());
        let blocked = plan.node_unavailable(&NodeId::parse("backend-server").unwrap());
        assert_eq!(blocked, vec![StepId::parse("read-backend").unwrap()]);
        assert_eq!(
            plan.step(&StepId::parse("read-frontend").unwrap())
                .unwrap()
                .status,
            StepStatus::Pending
        );
        let resumed = plan.node_available(&NodeId::parse("backend-server").unwrap());
        assert_eq!(resumed, vec![StepId::parse("read-backend").unwrap()]);
        let backend = plan.step(&StepId::parse("read-backend").unwrap()).unwrap();
        assert_eq!(backend.status, StepStatus::Pending);
        assert_eq!(
            backend.assigned_node.as_ref().unwrap().as_str(),
            "backend-server"
        );
    }

    #[test]
    fn a_write_step_has_no_alternative_node() {
        let inventory = fixture_inventory();
        let mut plan = plan();
        plan.annotate(&inventory, now());
        let patch = plan
            .step(&StepId::parse("patch-frontend").unwrap())
            .unwrap();
        assert_eq!(
            patch.assigned_node.as_ref().unwrap().as_str(),
            "frontend-server"
        );
    }
}
