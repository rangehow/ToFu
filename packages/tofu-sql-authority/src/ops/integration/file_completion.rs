//! Atomically publish a completed file writer checkpoint and its review evidence.

use super::*;
use crate::ops::{turns::read, worker_jobs};
use tofu_contracts::project_file_completion::{FileCompletion, FIELD};
use tofu_contracts::project_file_grant::MARKER;

pub(super) fn origin(
    session: &Session<'_>,
    payload: &Payload,
    owner: i64,
    task: &str,
    workspace: &Row,
    checkpoint: &str,
    now: f64,
) -> OpResult<Option<Value>> {
    let origin = Value::Object(origin_document(workspace.get("origin_json")));
    let proof = match payload.get(FIELD) {
        None if origin[MARKER].is_null() => return Ok(None),
        None => return Err(conflict("A resident file checkpoint requires its completion proof")),
        Some(value) => serde_json::from_value::<FileCompletion>(value.clone())
            .map_err(|_| protocol("Invalid project file completion proof"))?,
    };
    if payload.get("workspace_witness").is_none() || task != format!("conversation-attempt:{}", proof.attempt_id) {
        return Err(conflict("File completion requires its exact workspace and task"));
    }
    session.lock_key("turn_conversation", &format!("{owner}:{}", proof.conversation_id))?;
    let job = worker_jobs::claimed_job(session, task, owner, &json!(proof.worker_claim))?;
    if job["taskKind"] != "conversation-attempt"
        || job["payload"]["attemptId"] != proof.attempt_id
        || job["cancelRequestedAtMs"].as_i64().is_some_and(|value| value > 0)
    {
        return Err(conflict("File completion escaped its worker job"));
    }
    let turn_payload = json!({"user_id":owner,"conversation_id":proof.conversation_id,
        "turn_id":proof.turn_id,"include_projection":false});
    let attempt_payload = json!({"user_id":owner,"attempt_id":proof.attempt_id,
        "include_execution_config":true});
    let turn = read::turn_get(session, turn_payload.as_object().expect("Turn payload"))?;
    let attempt = read::attempt_get(session, attempt_payload.as_object().expect("Attempt payload"))?;
    proof.delivery_origin(&origin, &attempt, &turn, task, checkpoint, now).map(Some).map_err(conflict)
}
