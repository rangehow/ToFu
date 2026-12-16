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
///    `projectPath` (or the conversation's durable `settings.projectPath` when an
///    unattributed wake omitted `projectPath` from `config`), when it names *this*
///    conversation as the bound Coordinator.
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

    let mut candidate_projects: Vec<String> = Vec::new();
    let push_project_candidate = |out: &mut Vec<String>, raw: &str| {
        let trimmed = raw.trim().trim_end_matches('/');
        if !trimmed.is_empty() && !out.iter().any(|p| p == trimmed) {
            out.push(trimmed.to_owned());
        }
        let norm = super::super::tools::coordination_runtime::normalize_project_path(raw);
        let norm_trimmed = norm.trim_end_matches('/');
        if !norm_trimmed.is_empty() && !out.iter().any(|p| p == norm_trimmed) {
            out.push(norm_trimmed.to_owned());
        }
    };
    if let Some(project) = config
        .get("projectPath")
        .or_else(|| config.get("workspace"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        push_project_candidate(&mut candidate_projects, project);
    }
    // Fallback when an unattributed wake (e.g. control_conversation, queue drain,
    // or external CLI) omitted `projectPath` from `attempt_config`: read the
    // conversation's durable `settings.projectPath` so a bound Coordinator never
    // loses its board/report/dispatch authority.
    if candidate_projects.is_empty() {
        let conv_query = json!({
            "conv_id": conversation_id,
            "user_id": owner,
            "derive_messages": false,
        });
        if let Ok(doc) = client.query("conversation.get", conv_query.as_object(), None, None) {
            let settings = doc
                .get("settings")
                .or_else(|| doc.pointer("/metadata/settings"))
                .and_then(Value::as_object);
            if let Some(settings) = settings {
                let unavailable = settings.get("archived").and_then(Value::as_bool) == Some(true)
                    || settings.get("readOnly").and_then(Value::as_bool) == Some(true);
                if unavailable {
                    return Err(format!(
                        "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: \
                         conversation is archived or readOnly and cannot hold Coordinator authority."
                    ));
                }
                if let Some(proj) = settings
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    push_project_candidate(&mut candidate_projects, proj);
                }
            }
        }
    }
    if candidate_projects.is_empty() {
        return Err(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: the attempt \
             config and conversation settings carry no projectPath, so no Coordinator binding can \
             be resolved. {}",
            how_to_bind(owner, conversation_id, "the project path", None)
        ));
    }

    let mut found: Option<(String, String, Value, u64)> = None;
    let mut last_read_err: Option<(String, String, String)> = None;
    let candidate_queries: Vec<(String, String, serde_json::Map<String, Value>)> =
        candidate_projects
            .iter()
            .map(|candidate| {
                let digest = format!("{:x}", Sha256::digest(candidate.as_bytes()));
                let key = format!("{owner}:{digest}");
                let mut payload = serde_json::Map::new();
                payload.insert(
                    "namespace".to_owned(),
                    Value::String(COORDINATION_BINDING_NAMESPACE.to_owned()),
                );
                payload.insert("key".to_owned(), Value::String(key.clone()));
                payload.insert("user_id".to_owned(), json!(owner));
                (candidate.clone(), key, payload)
            })
            .collect();
    let results = if candidate_queries.len() == 1 {
        vec![client.query("record.get", Some(&candidate_queries[0].2), None, None)]
    } else {
        let reqs: Vec<(&str, Option<&serde_json::Map<String, Value>>)> = candidate_queries
            .iter()
            .map(|(_, _, payload)| ("record.get", Some(payload)))
            .collect();
        client.query_many_refs(&reqs, None)
    };
    for ((candidate, key, _), result) in candidate_queries.into_iter().zip(results) {
        match result {
            Ok(row) => {
                if let Some(version) = row["version"].as_u64().filter(|v| *v > 0) {
                    found = Some((candidate, key, row, version));
                    break;
                }
            }
            Err(error) => {
                last_read_err = Some((candidate, key, error.message));
            }
        }
    }
    let (project_path, row, version) = match found {
        Some((p, _k, r, v)) => (p, r, v),
        None => {
            if let Some((p, k, msg)) = last_read_err {
                return Err(format!(
                    "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: \
                     {COORDINATION_BINDING_NAMESPACE} key {k} for project {p} could not be \
                     read ({msg}). {}",
                    how_to_bind(owner, conversation_id, &p, None)
                ));
            }
            let primary = &candidate_projects[0];
            let digest = format!("{:x}", Sha256::digest(primary.as_bytes()));
            let key = format!("{owner}:{digest}");
            return Err(format!(
                "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: no live \
                 {COORDINATION_BINDING_NAMESPACE} record exists for project {primary} (looked up \
                 key {key}). {}",
                how_to_bind(owner, conversation_id, primary, None)
            ));
        }
    };
    let project_path = project_path.as_str();
    let availability = row["value"]
        .get("availability")
        .and_then(Value::as_str)
        .unwrap_or("available");
    if availability != "available" {
        return Err(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: project \
             {project_path} Coordinator binding is {availability:?} (binding revision {version}). {}",
            how_to_bind(owner, conversation_id, project_path, None)
        ));
    }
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

/// Re-read the project's `project.coordination.binding.v1` record to reconcile a
/// mid-turn binding revision bump (e.g., reaffirmation or metadata touch while
/// the exact same conversation stays bound).
///
/// Returns `Ok(Some(refreshed))` ONLY when the live binding still binds the exact
/// same `(owner, project_path, coordinator_id)` with `availability == "available"`
/// at a different positive `version`. Returns `Ok(None)` when the revision is
/// unchanged, and `Err(diagnostic)` when the binding is missing, unavailable, or
/// now belongs to another conversation.
pub(crate) fn refresh_live_binding_scope(
    client: &StorageV2Client,
    scope: &ReportScope,
) -> Result<Option<ReportScope>, String> {
    let project_path = scope.project_path.trim().trim_end_matches('/');
    let digest = format!("{:x}", Sha256::digest(project_path.as_bytes()));
    let key = format!("{}:{digest}", scope.owner);
    let query = json!({
        "namespace": COORDINATION_BINDING_NAMESPACE,
        "key": key,
        "user_id": scope.owner,
    });
    let row = client
        .query("record.get", query.as_object(), None, None)
        .map_err(|err| format!("failed to read live Coordinator binding: {}", err.message))?;
    let Some(version) = row["version"].as_u64().filter(|v| *v > 0) else {
        return Err(format!(
            "project {project_path} has no active Coordinator binding"
        ));
    };
    let val = &row["value"];
    let availability = val
        .get("availability")
        .and_then(Value::as_str)
        .unwrap_or("available");
    if availability != "available" {
        return Err(format!(
            "project {project_path} Coordinator binding is {availability:?} (revision {version})"
        ));
    }
    let bound_conv = val["conversationId"].as_str().unwrap_or_default();
    if bound_conv != scope.coordinator_id {
        return Err(format!(
            "project {project_path} is now bound to {bound_conv:?}, not {:?} (revision {version})",
            scope.coordinator_id
        ));
    }
    let stored_owner = val
        .get("user_id")
        .and_then(Value::as_u64)
        .or_else(|| val.get("owner").and_then(Value::as_u64));
    if stored_owner != Some(scope.owner)
        || val["projectPath"].as_str().map(|s| s.trim_end_matches('/')) != Some(project_path)
    {
        return Err(format!(
            "project {project_path} binding ownership/path no longer matches scope (revision {version})"
        ));
    }
    if version == scope.binding_revision {
        return Ok(None);
    }
    let mut refreshed = scope.clone();
    refreshed.binding_revision = version;
    Ok(Some(refreshed))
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
