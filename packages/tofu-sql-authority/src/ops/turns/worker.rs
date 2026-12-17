//! Turn-specific entry points for SQL worker publication.

use serde_json::Value;

use crate::codec::load;
use crate::error::OpResult;
use crate::ops::worker_jobs::{AfterCancel, Publication};
use crate::params;
use crate::session::Session;

pub(crate) fn require_owner_publication_claim(
    session: &Session<'_>,
    attempt_id: &str,
    task_id: &str,
    user_id: i64,
    proof: &Value,
) -> OpResult<()> {
    Publication::OwnerTurn.check(session, attempt_id, task_id, user_id, proof, AfterCancel::Deny)
}

pub(crate) fn owner_worker_can_settle(
    session: &Session<'_>,
    attempt: &str,
    task: &str,
    owner: i64,
    proof: &Value,
) -> OpResult<bool> {
    match Publication::OwnerTurn.check(session, attempt, task, owner, proof, AfterCancel::Settle) {
        Ok(()) => Ok(true),
        Err(crate::error::Failure::Storage(error)) if error.code == "database_conflict" => Ok(false),
        Err(error) => Err(error),
    }
}

/// Current running main-lane attempt, after the invoking Worker claim is verified.
pub(crate) fn current_main_attempt(
    session: &Session<'_>,
    owner: i64,
    conversation: &str,
    turn: &str,
    attempt: &str,
    task: &str,
) -> OpResult<Option<(Value, Value, String)>> {
    let row = session.fetch_one_for_update(
        "SELECT a.config_json, c.settings_json, a.dispatch_mode FROM storage_generation_attempts a \
         JOIN storage_conversation_turns t ON t.turn_id=a.turn_id AND t.conversation_id=a.conversation_id \
         JOIN storage_conversations c ON c.id=t.conversation_id AND c.user_id=t.user_id \
         WHERE t.user_id=? AND t.conversation_id=? AND t.turn_id=? AND t.current_attempt_id=? \
         AND a.attempt_id=t.current_attempt_id AND a.task_id=? AND a.status='running' \
         AND a.queue_state='' AND t.status='running' AND t.lane_id='main'",
        &params![owner, conversation, turn, attempt, task],
    )?;
    row.map(|row| Ok((load(row.get("config_json"))?, load(row.get("settings_json"))?, row.text("dispatch_mode"))))
        .transpose()
}
