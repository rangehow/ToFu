//! Finish the exact file writer checkpoint under its resident worker claim.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::project_file_grant::MARKER;
use crate::project_model_settlement::WorkerClaim;

pub const FIELD: &str = "project_file_completion";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileCompletion {
    pub worker_claim: WorkerClaim,
    pub attempt_id: String,
    pub conversation_id: String,
    pub turn_id: String,
}

impl FileCompletion {
    pub fn delivery_origin(
        &self,
        origin: &Value,
        attempt: &Value,
        turn: &Value,
        task: &str,
        checkpoint: &str,
        now: f64,
    ) -> Result<Value, &'static str> {
        let config = &attempt["config"];
        if task != format!("conversation-attempt:{}", self.attempt_id)
            || attempt["attemptId"] != self.attempt_id
            || attempt["taskId"] != task
            || attempt["status"] != "completed"
            || attempt["conversationId"] != self.conversation_id
            || attempt["turnId"] != self.turn_id
            || turn["turnId"] != self.turn_id
            || turn["conversationId"] != self.conversation_id
            || turn["currentAttemptId"] != self.attempt_id
            || turn["status"] != "completed"
            || !origin[MARKER].is_string()
            || origin[MARKER] != config[MARKER]
            || origin["conversationId"] != self.conversation_id
            || !origin["_projectDispatchAdmission"].is_object()
            || origin["_projectDispatchAdmission"] != config["_projectDispatchAdmission"]
            || origin["delivery"]["executorTaskId"] != task
            || origin["delivery"]["state"] != "working"
        {
            return Err("File completion does not match the completed Attempt and writer");
        }
        let mut published = origin.clone();
        published["delivery"] = json!({
            "state":"pending", "phase":"checkpointed", "taskOutcome":"completed",
            "executorTaskId":task, "checkpointSha":checkpoint, "updatedAt":now,
        });
        Ok(published)
    }
}
