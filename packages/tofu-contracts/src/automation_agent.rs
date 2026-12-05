//! Private identity of an automation's staged conversation Attempt.
//! Storage verifies the current run and worker claim before binding a job.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const ACTION: &str = "agent.run";
pub const ATTEMPT_FIELD: &str = "_automationAgentAttempt";
pub const QUEUE_FIELD: &str = "automation_agent_claim";
pub const BUDGET_FIELD: &str = "_automationAgentBudget";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentBudget {
    pub tokens: u64,
    pub deadline_ms: u64,
}

impl AgentBudget {
    pub fn admitted_by(&self, run: &Value) -> bool {
        self.tokens > 0
            && run["snapshot"]["policy"]["maxModelTokens"]
                .as_u64()
                .is_some_and(|maximum| self.tokens <= maximum)
            && run["deadlineAt"]
                .as_f64()
                .is_some_and(|seconds| self.deadline_ms == (seconds * 1000.0).floor() as u64)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptBinding {
    pub run_key: String,
    pub step_id: String,
    pub effect_key: String,
    pub conversation_id: String,
    pub objective_digest: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClaim {
    pub worker_id: String,
    pub fencing_token: u64,
}

pub struct AttemptIds {
    pub input_turn: String,
    pub output_turn: String,
    pub attempt: String,
}

impl AttemptBinding {
    pub fn attempt_ids(&self, digest: impl Fn(&[u8]) -> String) -> AttemptIds {
        let id = |kind| {
            let identity = format!(
                "tofu.automation-agent/v1\n{kind}\n{}\n{}",
                self.run_key, self.effect_key
            );
            format!("automation-{}", digest(identity.as_bytes()))
        };
        AttemptIds {
            input_turn: id("input"),
            output_turn: id("output"),
            attempt: id("attempt"),
        }
    }

    pub fn from_step(
        run_key: &str,
        run: &Value,
        step_id: &str,
        conversation_id: &str,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> Option<Self> {
        let effect_key = run["steps"][step_id]["effectKey"].as_str()?;
        let objective = run["steps"][step_id]["arguments"]["objective"].as_str()?;
        if [run_key, step_id, effect_key, conversation_id]
            .iter()
            .any(|value| value.is_empty() || value.trim() != *value)
        {
            return None;
        }
        Some(Self {
            run_key: run_key.into(),
            step_id: step_id.into(),
            effect_key: effect_key.into(),
            conversation_id: conversation_id.into(),
            objective_digest: digest(objective.as_bytes()),
        })
    }

    pub fn matches_objective(
        &self,
        objective: &Value,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> bool {
        objective
            .as_str()
            .is_some_and(|text| digest(text.as_bytes()) == self.objective_digest)
    }

    pub fn authorizes(
        &self,
        run: &Value,
        principal: &Value,
        now_ms: u64,
        claim: &QueueClaim,
        digest: impl Fn(&[u8]) -> String,
    ) -> bool {
        let Some(owner) = principal["owner_user_id"].as_u64().filter(|id| *id > 0) else {
            return false;
        };
        let tenant = principal["tenant_id"].as_str().unwrap_or_default();
        let state = &run["steps"][&self.step_id];
        run["contract"] == "tofu.automation-run/v1"
            && run["ownerId"] == owner
            && run["tenantId"].as_str().unwrap_or_default() == tenant
            && run["cancelCommand"].is_null()
            && run["fence"]["jobId"] == run["jobId"]
            && run["fence"]["workerId"] == claim.worker_id
            && run["fence"]["token"] == claim.fencing_token
            && matches!(
                run["status"].as_str(),
                Some("running" | "waiting_agent" | "reconciliation_required")
            )
            && run["deadlineAt"]
                .as_f64()
                .is_some_and(|deadline| now_ms as f64 / 1000.0 < deadline)
            && run["snapshot"]["steps"].as_array().is_some_and(|steps| {
                steps
                    .iter()
                    .any(|step| step["id"] == self.step_id && step["action"] == ACTION)
            })
            && matches!(
                state["status"].as_str(),
                Some("dispatching" | "waiting_agent" | "reconciliation_required")
            )
            && state["effectKey"] == self.effect_key
            && self.matches_objective(&state["arguments"]["objective"], &digest)
            && (state["output"].is_null()
                || state["output"]["conversationId"] == self.conversation_id)
            && ((state["arguments"]["conversationPolicy"] == "new"
                && new_conversation_id(&self.run_key, &self.effect_key, digest)
                    == self.conversation_id)
                || (state["arguments"]["conversationPolicy"] == "reuse"
                    && state["arguments"]["conversationId"] == self.conversation_id))
            && run["principal"]["scopes"]
                .as_array()
                .is_some_and(|scopes| scopes.iter().any(|scope| scope == "conversation.execute"))
            && child_principal(run, owner, tenant).as_ref() == Some(principal)
    }
}

pub fn new_conversation_id(
    run_key: &str,
    effect_key: &str,
    digest: impl FnOnce(&[u8]) -> String,
) -> String {
    let identity = format!("tofu.automation-agent-conversation/v1\n{run_key}\n{effect_key}");
    format!("automation-{}", digest(identity.as_bytes()))
}

pub fn child_principal(run: &Value, owner: u64, tenant: &str) -> Option<Value> {
    let id = run["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 200)?;
    let tenant = (!tenant.is_empty()).then_some(tenant);
    Some(json!({
        "kind": "system",
        "subject_id": format!("automation:{id}"),
        "owner_user_id": owner,
        "tenant_id": tenant,
        "scopes": ["conversation.execute"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_queue_proof_requires_live_effect_and_the_narrow_system_principal() {
        let claim = QueueClaim {
            worker_id: "worker".into(),
            fencing_token: 4,
        };
        let run = json!({
            "contract":"tofu.automation-run/v1","id":"r1","ownerId":3,"tenantId":"org",
            "jobId":"parent","status":"running","deadlineAt":25.0,
            "principal":{"scopes":["automations:execute","conversation.execute"]},
            "fence":{"jobId":"parent","workerId":"worker","token":4},
            "snapshot":{"steps":[{"id":"ask","action":"agent.run"}],"policy":{"maxModelTokens":32}},
            "steps":{"ask":{"status":"dispatching","effectKey":"r1:ask",
                "arguments":{"conversationPolicy":"reuse","conversationId":"conv","objective":"approved"}}},
        });
        let digest = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let binding =
            AttemptBinding::from_step("owned-run-key", &run, "ask", "conv", digest).unwrap();
        let principal = child_principal(&run, 3, "org").unwrap();
        assert!(binding.authorizes(&run, &principal, 24_999, &claim, digest));
        assert!(AgentBudget {
            tokens: 32,
            deadline_ms: 25_000
        }
        .admitted_by(&run));
        assert!(!AgentBudget {
            tokens: 33,
            deadline_ms: 25_000
        }
        .admitted_by(&run));
        let other = AttemptBinding {
            run_key: "another-owner-run-key".into(),
            ..binding.clone()
        };
        assert_ne!(
            binding.attempt_ids(digest).attempt,
            other.attempt_ids(digest).attempt
        );
        assert!(!binding.authorizes(&run, &principal, 25_000, &claim, digest));
        let foreign = child_principal(&run, 3, "other").unwrap();
        assert!(!binding.authorizes(&run, &foreign, 24_999, &claim, digest));
        let mut changed = run.clone();
        changed["steps"]["ask"]["arguments"]["conversationId"] = json!("other");
        assert!(!binding.authorizes(&changed, &principal, 24_999, &claim, digest));
        changed = run.clone();
        changed["cancelCommand"] = json!({"id":"stopped"});
        assert!(!binding.authorizes(&changed, &principal, 24_999, &claim, digest));
        let mut elevated = principal;
        elevated["kind"] = json!("user");
        assert!(!binding.authorizes(&run, &elevated, 24_999, &claim, digest));
    }
}
