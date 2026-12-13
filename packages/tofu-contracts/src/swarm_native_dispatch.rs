//! Exact parent, role and free-route evidence for native Swarm members.

use crate::direct_model_pricing::DirectModelPriceWitness;
use crate::project_model_settlement::WorkerClaim;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

    fn is_direct_dependent_of(&self, root: &Self) -> bool {
        self.depends_on.as_slice() == [root.agent_id.as_str()]
            && self.agent_id != root.agent_id
            && self.additional_agents.is_empty()
            && root.depends_on.is_empty()
            && self.conversation_id == root.conversation_id
            && self.turn_id == root.turn_id
            && self.attempt_id == root.attempt_id
            && self.call_id == root.call_id
    }

    /// Preserve the original singleton Worker payload for in-flight runs.
    pub fn freeze_dependents(
        payload: &mut Value,
        dependents: &[&Self],
    ) -> Result<(), serde_json::Error> {
        match dependents {
            [] => {}
            [dependent] => payload["dependent"] = serde_json::to_value(dependent)?,
            _ => payload["dependents"] = serde_json::to_value(dependents)?,
        }
        Ok(())
    }

    pub fn frozen_dependents(&self, payload: &Value) -> Result<Vec<Self>, &'static str> {
        let malformed = "Invalid frozen Swarm dependents";
        let dependents: Vec<Self> = match (payload.get("dependent"), payload.get("dependents")) {
            (None, None) => Vec::new(),
            (Some(single), None) => {
                vec![serde_json::from_value(single.clone()).map_err(|_| malformed)?]
            }
            (None, Some(many)) => {
                let many: Vec<Self> =
                    serde_json::from_value(many.clone()).map_err(|_| malformed)?;
                if many.len() < 2 {
                    return Err(malformed);
                }
                many
            }
            _ => return Err(malformed),
        };
        let mut seen = BTreeSet::new();
        if !dependents.iter().all(|dependent| {
            dependent.is_direct_dependent_of(self) && seen.insert(dependent.agent_id.as_str())
        }) {
            return Err(malformed);
        }
        Ok(dependents)
    }

    /// All independent, or one prerequisite shared by every other member.
    fn valid_dependencies(&self) -> bool {
        let members = std::iter::once((self.agent_id.as_str(), self.depends_on.as_slice())).chain(
            self.additional_agents
                .iter()
                .map(|agent| (agent.agent_id.as_str(), agent.depends_on.as_slice())),
        );
        if members
            .clone()
            .all(|(_, prerequisites)| prerequisites.is_empty())
        {
            return true;
        }
        let mut roots = members
            .clone()
            .filter(|(_, prerequisites)| prerequisites.is_empty());
        let Some((root, _)) = roots.next() else {
            return false;
        };
        roots.next().is_none()
            && members
                .filter(|(agent, _)| *agent != root)
                .all(|(_, prerequisites)| prerequisites == [root])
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample_launch() -> NativeSwarmLaunch {
        NativeSwarmLaunch {
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            call_id: "call-1".into(),
            agent_id: "lead".into(),
            role: "researcher".into(),
            objective: "Gather facts".into(),
            depends_on: Vec::new(),
            additional_agents: vec![
                NativeSwarmAgent {
                    agent_id: "synth".into(),
                    role: "writer".into(),
                    objective: "Draft report".into(),
                    depends_on: vec!["lead".into()],
                },
                NativeSwarmAgent {
                    agent_id: "check".into(),
                    role: "reviewer".into(),
                    objective: "Verify report".into(),
                    depends_on: vec!["lead".into()],
                },
            ],
            parent_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            price: DirectModelPriceWitness {
                revision: 1,
                offering: "off-1".into(),
                deployment: "dep-1".into(),
                model: "gpt-5".into(),
                provider: "openai".into(),
                tenant_label: String::new(),
                output_tokens: 1024,
                margin: 1.0,
            },
        }
    }

    #[test]
    fn native_run_digest_and_launch_validation_enforce_roles_and_dependency_shapes() {
        let digest = "a".repeat(64);
        assert_eq!(
            native_run_digest(&format!("{RUN_ID_PREFIX}{digest}")),
            Some(digest.as_str())
        );
        assert_eq!(native_run_digest(&format!("{RUN_ID_PREFIX}short")), None);
        assert_eq!(
            native_run_digest(&format!("{RUN_ID_PREFIX}{}", "A".repeat(64))),
            None
        );

        let launch = sample_launch();
        assert!(launch.valid());

        // Independent parallel agents (all empty depends_on) are valid.
        let mut independent = launch.clone();
        for a in &mut independent.additional_agents {
            a.depends_on.clear();
        }
        assert!(independent.valid());

        // Chained/multi-root dependencies, duplicate agent_id, unknown role, and zero token rejected.
        let mut chained = launch.clone();
        chained.additional_agents[1].depends_on = vec!["synth".into()];
        assert!(!chained.valid());

        let mut dup = launch.clone();
        dup.additional_agents[1].agent_id = "synth".into();
        assert!(!dup.valid());

        let mut bad_role = launch.clone();
        bad_role.role = "admin".into();
        assert!(!bad_role.valid());

        let mut zero_fence = launch;
        zero_fence.parent_claim.fencing_token = 0;
        assert!(!zero_fence.valid());
    }

    #[test]
    fn worker_plans_freeze_and_thaw_single_and_multiple_dependents_safely() {
        let plans = sample_launch().into_worker_plans();
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].agent_id, "lead");
        assert!(plans[0].additional_agents.is_empty());
        assert_eq!(plans[1].agent_id, "synth");
        assert_eq!(plans[2].agent_id, "check");

        // 0 dependents -> payload untouched, frozen_dependents returns empty.
        let mut empty_payload = json!({});
        NativeSwarmLaunch::freeze_dependents(&mut empty_payload, &[]).unwrap();
        assert!(plans[0]
            .frozen_dependents(&empty_payload)
            .unwrap()
            .is_empty());

        // 1 dependent -> stored under `dependent`.
        let mut single_payload = json!({});
        NativeSwarmLaunch::freeze_dependents(&mut single_payload, &[&plans[1]]).unwrap();
        assert!(single_payload.get("dependent").is_some());
        assert!(single_payload.get("dependents").is_none());
        let thawed_one = plans[0].frozen_dependents(&single_payload).unwrap();
        assert_eq!(thawed_one.len(), 1);
        assert_eq!(thawed_one[0].agent_id, "synth");

        // 2 dependents -> stored under `dependents`.
        let mut many_payload = json!({});
        NativeSwarmLaunch::freeze_dependents(&mut many_payload, &[&plans[1], &plans[2]]).unwrap();
        assert!(many_payload.get("dependents").is_some());
        let thawed_many = plans[0].frozen_dependents(&many_payload).unwrap();
        assert_eq!(thawed_many.len(), 2);

        // Rejects singleton inside `dependents`, both keys simultaneously, duplicate agent, or wrong root.
        assert_eq!(
            plans[0]
                .frozen_dependents(&json!({"dependents": [plans[1]]}))
                .unwrap_err(),
            "Invalid frozen Swarm dependents"
        );
        assert_eq!(
            plans[0]
                .frozen_dependents(
                    &json!({"dependent": plans[1], "dependents": [plans[1], plans[2]]})
                )
                .unwrap_err(),
            "Invalid frozen Swarm dependents"
        );
        assert_eq!(
            plans[0]
                .frozen_dependents(&json!({"dependents": [plans[1], plans[1]]}))
                .unwrap_err(),
            "Invalid frozen Swarm dependents"
        );
    }
}
