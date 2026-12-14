//! Deterministic resolution of the project's bound-Coordinator scope for one Turn.
//!
//! The authority to write the Coordinator board (`update_task_progress`) or publish a
//! report (`report_to_user`) belongs to a **live attempt of the project's currently
//! bound Coordinator conversation**. That identity is resolved here from the calling
//! conversation/turn plus storage — never from a value the caller has to invent — and
//! every refusal names the conversation, the attempt sought, the state found, and how
//! to bind it.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::{ReportScope, WakeAttribution, ATTEMPT_SCOPE};
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;
use tofu_storage_client::StorageV2Client;

use super::read_turn_record;

/// Resolve the bound Coordinator scope for the Turn that is executing right now.
///
/// Sources, in order:
/// 1. the Turn's own explicit scope (`_coordinatorReportScope`), which must match the
///    executor config verbatim;
/// 2. the project's `project.coordination.binding.v1` record for the Turn's
///    `projectPath`, when it names *this* conversation as the bound Coordinator.
///
/// An unattributed attempt config is authorised only while the Turn record proves it is
/// the live main-lane attempt (`currentAttemptId` is this attempt); worker and DAG-node
/// configs never inherit Coordinator authority. `Err` carries an actionable refusal.
pub(crate) fn resolve_scope(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<ReportScope, String> {
    resolve_scope_with_turn(
        client,
        owner,
        conversation_id,
        turn_id,
        attempt_id,
        config,
        None,
    )
}

/// Same as [`resolve_scope`], reusing a preloaded Turn record from the caller
/// when available so startup never issues a duplicate `turn.get` RPC.
pub(crate) fn resolve_scope_with_turn(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    config: &serde_json::Map<String, Value>,
    preloaded_turn: Option<&Value>,
) -> Result<ReportScope, String> {
    let config_value = Value::Object(config.clone());
    let attribution = tofu_contracts::coordinator_report::wake_attribution(&config_value);
    if let Some(explicit) = config.get(ATTEMPT_SCOPE) {
        let scope = serde_json::from_value::<ReportScope>(explicit.clone())
            .ok()
            .filter(|scope| scope.owner == owner && scope.coordinator_id == conversation_id);
        let Some(scope) = scope else {
            return Err(format!(
                "conversation {conversation_id}, attempt {attempt_id}: the Turn's explicit \
                 Coordinator scope ({ATTEMPT_SCOPE}) does not name this owner and conversation. {}",
                how_to_bind(owner, conversation_id, "the project path", None)
            ));
        };
        return if scope.authorizes_attempt_config(&config_value) {
            Ok(scope)
        } else {
            Err(format!(
                "conversation {conversation_id}, attempt {attempt_id}: the Turn's explicit \
                 Coordinator scope names project {} with binding revision {}, which this \
                 attempt's config does not authorise.",
                scope.project_path, scope.binding_revision
            ))
        };
    }

    let project = config
        .get("projectPath")
        .or_else(|| config.get("workspace"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let Some(project) = project else {
        return Err(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: the attempt \
             config carries no projectPath, so no Coordinator binding can be resolved. {}",
            how_to_bind(owner, conversation_id, "the project path", None)
        ));
    };
    let project_path = project.trim_end_matches('/');
    let digest = format!("{:x}", Sha256::digest(project_path.as_bytes()));
    let key = format!("{owner}:{digest}");
    let query = json!({
        "namespace": COORDINATION_BINDING_NAMESPACE,
        "key": key,
        "user_id": owner,
    });
    let row = client
        .query("record.get", query.as_object(), None, None)
        .map_err(|error| {
            format!(
                "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: \
                 {COORDINATION_BINDING_NAMESPACE} key {key} for project {project_path} could not be \
                 read ({}). {}",
                error.message,
                how_to_bind(owner, conversation_id, project_path, None)
            )
        })?;
    let Some(version) = row["version"].as_u64().filter(|version| *version > 0) else {
        return Err(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: no live \
             {COORDINATION_BINDING_NAMESPACE} record exists for project {project_path} (looked up \
             key {key}). {}",
            how_to_bind(owner, conversation_id, project_path, None)
        ));
    };
    let bound = row["value"]["conversationId"].as_str().unwrap_or_default();
    if bound != conversation_id {
        return Err(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: project \
             {project_path} is currently bound to Coordinator conversation \
             {bound}, not to this conversation {conversation_id} (binding revision {version}). {}",
            how_to_bind(owner, conversation_id, project_path, Some(bound))
        ));
    }
    let scope = ReportScope {
        owner,
        project_path: row["value"]["projectPath"]
            .as_str()
            .filter(|path| !path.is_empty())
            .unwrap_or(project_path)
            .to_owned(),
        coordinator_id: conversation_id.to_owned(),
        binding_revision: version,
    };
    match attribution {
        WakeAttribution::Worker => {
            return Err(format!(
                "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: the attempt \
                 config attributes this Turn to a delegated worker or a DAG node \
                 (sessionRole / dagCoordinatorWake / dagNodeId / _delegatedWorkerScope), which never \
                 inherits the project board. Write the board from conversation \
                 {conversation_id}'s own live Turn instead."
            ));
        }
        WakeAttribution::ExplicitScope | WakeAttribution::CoordinatorWake => {
            return if scope.authorizes_attempt_config(&config_value) {
                Ok(scope)
            } else {
                Err(format!(
                    "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: the \
                     Turn's Coordinator wake provenance names a different project path than \
                     {project_path}. {}",
                    how_to_bind(owner, conversation_id, project_path, None)
                ))
            };
        }
        WakeAttribution::Unattributed => {}
    }

    // The only remaining proof is the Turn record itself: a Turn dispatched straight onto
    // the bound Coordinator conversation carries no wake provenance, so its authority comes
    // from being that conversation's live main-lane attempt. A settled, superseded, or
    // replaced Turn has cleared `currentAttemptId` and can never write the board.
    let owned_turn;
    let turn = match preloaded_turn {
        Some(turn) => turn,
        None => {
            owned_turn = read_turn_record(client, owner, conversation_id, turn_id).map_err(|error| {
                format!(
                    "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: the Turn record \
                     could not be read ({}), so this Turn cannot prove it is the live attempt of the bound \
                     Coordinator conversation. {}",
                    error.message,
                    how_to_bind(owner, conversation_id, project_path, None)
                )
            })?;
            &owned_turn
        }
    };
    let lane = turn["laneId"].as_str().unwrap_or_default();
    let current = turn["currentAttemptId"].as_str().unwrap_or_default();
    let status = turn["status"].as_str().unwrap_or_default();
    if lane == "main" && current == attempt_id {
        return Ok(scope);
    }
    Err(format!(
        "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: found lane {lane:?} \
         status {status:?} currentAttemptId {current:?} — attempt {attempt_id} is not the live \
         main-lane attempt of this Turn, so a settled, superseded, or dead Turn cannot write the \
         board. Retry from the live Turn of conversation {conversation_id}. {}",
        how_to_bind(owner, conversation_id, project_path, None)
    ))
}

/// The exact storage write that binds `conversation_id` as the project's Coordinator.
fn how_to_bind(
    owner: u64,
    conversation_id: &str,
    project_path: &str,
    bound: Option<&str>,
) -> String {
    let project = project_path.trim().trim_end_matches('/');
    let digest = format!("{:x}", Sha256::digest(project.as_bytes()));
    let replace = match bound {
        Some(bound) if !bound.is_empty() => format!(" (currently bound to {bound})"),
        _ => String::new(),
    };
    format!(
        "Bind conversation {conversation_id} as the project's Coordinator{replace} by writing \
         {COORDINATION_BINDING_NAMESPACE} key {owner}:{digest} = {{\"owner\":{owner},\
         \"user_id\":{owner},\"projectPath\":\"{project}\",\"conversationId\":\"{conversation_id}\"}}, \
         then retry from that conversation's live Turn."
    )
}
