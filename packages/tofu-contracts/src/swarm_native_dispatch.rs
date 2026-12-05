//! Exact parent, role and free-route evidence for native Swarm members.

use crate::direct_model_pricing::DirectModelPriceWitness;
use crate::project_model_settlement::WorkerClaim;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const LAUNCH_MODE: &str = "native_launch";
pub const WORKER_JOB_KIND: &str = "swarm-native-worker";
pub const SQLITE_CAPABILITY: &str = "ownerScopedSwarmDispatch";
pub const RUN_ID_PREFIX: &str = "swarm-run:";

pub fn native_run_digest(run: &str) -> Option<&str> {
    let digest = run.strip_prefix(RUN_ID_PREFIX)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(digest)
}
pub const WORKER_TASK_PREFIX: &str = "swarm-native-worker:";
pub const WORKER_JOB_CONTRACT: &str = "tofu.swarm-native-worker/v1";
pub const DEPENDENCY_NOT_RELEASED: &str = "swarm_dependency_not_released";
pub const MODEL_OUTCOME_UNCONFIRMED: &str = "swarm_model_outcome_unconfirmed";
pub const RUN_CANCELLED: &str = "swarm_run_cancelled";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSwarmAgent {
    pub agent_id: String,
    pub role: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSwarmLaunch {
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub call_id: String,
    pub agent_id: String,
    pub role: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_agents: Vec<NativeSwarmAgent>,
    pub parent_claim: WorkerClaim,
    pub price: DirectModelPriceWitness,
}

impl NativeSwarmLaunch {
    pub fn into_worker_plans(mut self) -> Vec<Self> {
        let others = std::mem::take(&mut self.additional_agents);
        let mut plans = Vec::with_capacity(1 + others.len());
        for agent in others {
            plans.push(Self {
                agent_id: agent.agent_id,
                role: agent.role,
                objective: agent.objective,
                depends_on: agent.depends_on,
                ..self.clone()
            });
        }
        plans.insert(0, self);
        plans
    }

    pub fn is_direct_dependent_of(&self, root: &Self) -> bool {
        self.depends_on.as_slice() == [root.agent_id.as_str()]
            && self.additional_agents.is_empty()
            && root.depends_on.is_empty()
            && self.conversation_id == root.conversation_id
            && self.turn_id == root.turn_id
            && self.attempt_id == root.attempt_id
            && self.call_id == root.call_id
    }

    /// Independent members or one exact edge between the two members of this launch.
    fn valid_dependencies(&self) -> bool {
        if self.depends_on.is_empty()
            && self
                .additional_agents
                .iter()
                .all(|a| a.depends_on.is_empty())
        {
            return true;
        }
        let [other] = self.additional_agents.as_slice() else {
            return false;
        };
        (self.depends_on.as_slice() == [other.agent_id.as_str()] && other.depends_on.is_empty())
            || (other.depends_on.as_slice() == [self.agent_id.as_str()]
                && self.depends_on.is_empty())
    }

    pub fn valid(&self) -> bool {
        let bounded_id = |value: &str| {
            !value.is_empty()
                && value.len() <= 128
                && value == value.trim()
                && !value.contains('\0')
        };
        let valid_agent = |id: &str, role: &str, objective: &str| {
            bounded_id(id)
                && matches!(
                    role,
                    "researcher" | "analyst" | "reviewer" | "writer" | "general"
                )
                && !objective.is_empty()
                && objective == objective.trim()
                && !objective.contains('\0')
        };
        let mut seen = BTreeSet::from([self.agent_id.as_str()]);
        [
            &self.conversation_id,
            &self.turn_id,
            &self.attempt_id,
            &self.call_id,
        ]
        .into_iter()
        .all(|value| bounded_id(value))
            && valid_agent(&self.agent_id, &self.role, &self.objective)
            && self.additional_agents.iter().all(|agent| {
                seen.insert(agent.agent_id.as_str())
                    && valid_agent(&agent.agent_id, &agent.role, &agent.objective)
            })
            && self.valid_dependencies()
            && self.parent_claim.fencing_token > 0
            && bounded_id(&self.parent_claim.worker_id)
            && self.price.valid()
    }
}
