//! The live resident and its completed Turn jointly authorize a file checkpoint.

use super::*;
use crate::worker_job::{require_conversation_publication_claim, PublicationClaim};
use tofu_contracts::project_file_completion::{FileCompletion, FIELD};
use tofu_contracts::project_file_grant::MARKER;

pub(super) fn origin(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
    workspace: &Workspace,
    checkpoint: &str,
    now: f64,
) -> io::Result<Option<Value>> {
    let origin = origin_document(&workspace.origin_raw);
    let proof = match request.payload.get(FIELD) {
        None if origin[MARKER].is_null() => return Ok(None),
        None => {
            return Err(conflict(
                "A resident file checkpoint requires its completion proof",
            ))
        }
        Some(value) => serde_json::from_value::<FileCompletion>(value.clone())
            .map_err(|_| invalid_input("Invalid project file completion proof"))?,
    };
    if request.payload.get("workspace_witness").is_none()
        || workspace.task_id != format!("conversation-attempt:{}", proof.attempt_id)
    {
        return Err(conflict(
            "File completion requires its exact workspace and task",
        ));
    }
    let claim = PublicationClaim {
        worker_id: proof.worker_claim.worker_id.clone(),
        fencing_token: proof.worker_claim.fencing_token,
    };
    require_conversation_publication_claim(
        database,
        tx,
        &proof.attempt_id,
        &workspace.task_id,
        Some(&claim),
        false,
        false,
    )?;
    let turn = crate::turn::get_with_projection(
        database,
        tx,
        &proof.conversation_id,
        &proof.turn_id,
        false,
        None,
    )?
    .ok_or_else(|| conflict("File completion Turn is missing"))?;
    let attempt = crate::turn::attempt_get_with_config(database, tx, &proof.attempt_id, true)?
        .ok_or_else(|| conflict("File completion Attempt is missing"))?;
    proof
        .delivery_origin(
            &origin,
            &serde_json::from_slice(&attempt).map_err(io::Error::other)?,
            &serde_json::from_slice(&turn).map_err(io::Error::other)?,
            &workspace.task_id,
            checkpoint,
            now,
        )
        .map(Some)
        .map_err(conflict)
}
