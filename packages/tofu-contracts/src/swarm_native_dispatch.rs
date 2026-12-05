//! Exact parent, role and free-route evidence for a single native Swarm worker.

use crate::direct_model_pricing::DirectModelPriceWitness;
use crate::project_model_settlement::WorkerClaim;
use serde::{Deserialize, Serialize};

pub const LAUNCH_MODE: &str = "native_launch";
pub const WORKER_JOB_KIND: &str = "swarm-native-worker";
pub const SQLITE_CAPABILITY: &str = "ownerScopedSwarmDispatch";
pub const RUN_ID_PREFIX: &str = "swarm-run:";

pub fn native_run_digest(run: &str) -> Option<&str> {
    let digest = run.strip_prefix(RUN_ID_PREFIX)?;
    (digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then_some(digest)
}
pub const WORKER_TASK_PREFIX: &str = "swarm-native-worker:";
pub const WORKER_JOB_CONTRACT: &str = "tofu.swarm-native-worker/v1";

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
    pub parent_claim: WorkerClaim,
    pub price: DirectModelPriceWitness,
}

impl NativeSwarmLaunch {
    pub fn valid(&self) -> bool {
        let bounded_id = |value: &str| {
            !value.is_empty()
                && value.len() <= 128
                && value == value.trim()
                && !value.contains('\0')
        };
        [
            &self.conversation_id,
            &self.turn_id,
            &self.attempt_id,
            &self.call_id,
            &self.agent_id,
        ]
        .into_iter()
        .all(|value| bounded_id(value))
            && matches!(
                self.role.as_str(),
                "researcher" | "analyst" | "reviewer" | "writer" | "general"
            )
            && !self.objective.is_empty()
            && self.objective == self.objective.trim()
            && !self.objective.contains('\0')
            && self.parent_claim.fencing_token > 0
            && bounded_id(&self.parent_claim.worker_id)
            && self.price.valid()
    }
}
