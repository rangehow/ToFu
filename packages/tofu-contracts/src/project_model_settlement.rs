//! Exact settlement of already-entered project model requests.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const FIELD: &str = "project_model_settlement";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerClaim {
    pub worker_id: String,
    pub fencing_token: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettlement {
    pub assignment_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
    pub intent: Value,
    pub used_tokens: Option<u64>,
}

impl ModelSettlement {
    pub fn valid(&self) -> bool {
        let valid_id = |id: &str| !id.is_empty() && id.len() <= 256 && !id.contains('\0');
        [
            &self.assignment_id,
            &self.conversation_id,
            &self.turn_id,
            &self.attempt_id,
            &self.task_id,
            &self.worker_claim.worker_id,
        ]
        .iter()
        .all(|id| valid_id(id))
            && self.task_id == format!("conversation-attempt:{}", self.attempt_id)
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
            && self.intent["phase"] == "dispatch_intent"
            && self.intent["root_task_id"] == self.task_id
            && self.intent["attempt_task_id"] == self.task_id
            && self.intent["attempt_ordinal"]
                .as_u64()
                .is_some_and(|ordinal| ordinal > 0)
            && self.intent["reserved_tokens"]
                .as_u64()
                .is_some_and(|tokens| tokens > 0)
            && self
                .used_tokens
                .is_none_or(|tokens| tokens <= i64::MAX as u64)
    }

    pub fn matches_attempt(
        &self,
        attempt: &Value,
        turn: &Value,
        owner: u64,
        project: &str,
    ) -> bool {
        let config = &attempt["config"];
        let admission = &config["_projectDispatchAdmission"];
        attempt["attemptId"] == self.attempt_id
            && attempt["conversationId"] == self.conversation_id
            && attempt["turnId"] == self.turn_id
            && attempt["taskId"] == self.task_id
            && attempt["status"] == "running"
            && turn["turnId"] == self.turn_id
            && turn["conversationId"] == self.conversation_id
            && turn["currentAttemptId"] == self.attempt_id
            && admission["assignmentId"] == self.assignment_id
            && admission["owner"] == owner
            && admission["projectPath"] == project
            && admission["recipientId"] == self.conversation_id
            && (config["_projectConsultationV1"].is_string()
                || config[crate::project_file_grant::MARKER].is_string())
    }

    pub fn settle(
        &self,
        assignment: &Value,
        owner: u64,
        project: &str,
    ) -> Result<Option<Value>, &'static str> {
        if assignment["id"] != self.assignment_id
            || assignment["grant"]["owner"] != owner
            || assignment["request"]["projectPath"] != project
            || assignment["request"]["recipientId"] != self.conversation_id
            || assignment["execution"]["turnId"] != self.turn_id
            || assignment["execution"]["attemptId"] != self.attempt_id
        {
            return Err("Project settlement escaped its assignment");
        }
        let ordinal = &self.intent["attempt_ordinal"];
        let attempts = assignment["modelAttempts"]
            .as_array()
            .ok_or("Project model accounting is absent")?;
        let mut matched = attempts.iter().enumerate().filter(|(_, entry)| {
            entry["root_task_id"] == self.task_id && &entry["attempt_ordinal"] == ordinal
        });
        let (index, previous) = matched
            .next()
            .ok_or("Project model intent was not recorded")?;
        if matched.next().is_some() {
            return Err("Project model intent appears more than once");
        }
        let mut next = self.intent.clone();
        next["phase"] = json!("settled");
        next["usage_complete"] = json!(self.used_tokens.is_some());
        next["reported_tokens"] = json!(self.used_tokens.unwrap_or(0));
        next["account_observed_tokens"] = next["reported_tokens"].clone();
        if previous == &next {
            return Ok(None);
        }
        if previous != &self.intent {
            return Err("Project model intent changed before settlement");
        }
        let mut settled = attempts.clone();
        settled[index] = next;
        Ok(Some(json!(settled)))
    }
}
