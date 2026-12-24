//! CAS document helpers and project follow-up lifecycle transitions.

use super::*;

// ── CAS publication ────────────────────────────────────────────────────────

pub(super) fn doc_change(
    collection: &str,
    id: &str,
    expected_version: i64,
    value: Value,
) -> Result<Value, DispatchError> {
    if !is_dispatch_identity(id) {
        return Err(DispatchError::Invalid(format!(
            "Document id '{id}' in '{collection}' is not a valid dispatch identity \
             ([A-Za-z0-9._:-], 1..=256 chars)"
        )));
    }
    Ok(json!({
        "collection": collection,
        "id": id,
        "expected_version": expected_version,
        "value": value,
    }))
}

pub(super) fn collect_changes<T>(
    collection: &str,
    prev: &BTreeMap<String, T>,
    next: &BTreeMap<String, T>,
    versions: &BTreeMap<String, i64>,
) -> Result<Vec<Value>, DispatchError>
where
    T: PartialEq + serde::Serialize,
{
    let mut changes = Vec::new();
    for (id, value) in next {
        if prev.get(id) == Some(value) {
            continue;
        }
        let expected = versions.get(id).copied().unwrap_or(0);
        changes.push(doc_change(
            collection,
            id,
            expected,
            serde_json::to_value(value).map_err(|error| {
                DispatchError::Invalid(format!("cannot serialize {collection}/{id}: {error}"))
            })?,
        )?);
    }
    Ok(changes)
}

pub(super) fn lifecycle_from_state(
    state: &Map<String, Value>,
) -> Result<ProjectLifecycle, DispatchError> {
    match state.get(PROJECT_LIFECYCLE) {
        None => Ok(ProjectLifecycle::default()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
            DispatchError::Conflict(format!("Invalid project lifecycle record: {error}"))
        }),
    }
}

pub(crate) async fn admits_new_project_work(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<bool, DispatchError> {
    let (_, _, state) = read_head(routes, owner, project).await?;
    Ok(lifecycle_from_state(&state)?.admits_new_work())
}

pub(super) async fn legacy_open_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Vec<String>, DispatchError> {
    let (assignments, _) = read_collection(routes, owner, project, "assignments", |value| {
        Ok(value.clone())
    })
    .await?;
    Ok(assignments
        .into_iter()
        .filter_map(|(id, row)| {
            let closed = row["grant"]["revoked"] == true
                || row["review"]["decision"] == "reject"
                || matches!(
                    row["delivery"]["status"].as_str(),
                    Some("delivered" | "closed")
                );
            (!closed).then_some(id)
        })
        .collect())
}

pub(super) async fn lifecycle_projection(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    snapshot: &DispatchSnapshot,
) -> Result<Value, DispatchError> {
    let lifecycle = lifecycle_from_state(&snapshot.head_state)?;
    let open_nodes: Vec<_> = snapshot
        .active_nodes()
        .into_values()
        .filter(|node| !node.state.is_terminal())
        .map(|node| json!({"nodeId": node.node_id, "title": node.title, "state": node.state}))
        .collect();
    let open_decisions: Vec<_> = live_redline_decisions(snapshot, now_millis())
        .into_iter()
        .map(|decision| decision.decision_id)
        .collect();
    let open_assignments =
        if lifecycle.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived {
            legacy_open_assignments(routes, owner, project).await?
        } else {
            Vec::new()
        };
    Ok(json!({
        "state": lifecycle.display_state(!open_nodes.is_empty() || !open_decisions.is_empty() || !open_assignments.is_empty()),
        "revision": lifecycle.revision,
        "dagRevision": snapshot.dag_revision,
        "reason": lifecycle.reason,
        "updatedAtMs": lifecycle.updated_at_ms,
        "acceptsNewWork": lifecycle.admits_new_work(),
        "openNodes": open_nodes,
        "openDecisionIds": open_decisions,
        "openAssignmentIds": open_assignments,
    }))
}

pub(crate) async fn project_lifecycle(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
) -> Result<Value, DispatchError> {
    lifecycle_projection(
        routes,
        user_id,
        project_path,
        &load_snapshot(routes, user_id, project_path).await?,
    )
    .await
}

pub(crate) async fn office_project_follow_up(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<Value, DispatchError> {
    let (_, _, head) = read_head(routes, owner, project).await?;
    let lifecycle = lifecycle_from_state(&head)?;
    if lifecycle.state != tofu_project::project_lifecycle::ProjectFollowUp::Archived {
        return Ok(json!(lifecycle.display_state(false)));
    }
    Ok(project_lifecycle(routes, owner, project).await?["state"].clone())
}

pub(crate) struct FollowUpChange<'a> {
    pub action: FollowUpAction,
    pub expected_revision: u64,
    pub reason: &'a str,
    pub command_id: &'a str,
    pub delegated: Option<DelegatedFollowUp<'a>>,
}

pub(crate) struct DelegatedFollowUp<'a> {
    conversation: &'a str,
    turn: &'a str,
    tenant: Option<&'a str>,
    evidence_revision: Option<u64>,
}

pub async fn router_project_follow_up(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn: &str,
    tenant: Option<&str>,
    arguments: &Value,
) -> Result<Value, DispatchError> {
    let raw_path = arguments["projectPath"].as_str().unwrap_or_default();
    let project =
        tofu_channels_router::router::scoped_directive::normalize_exact_project_path(raw_path)
            .map_err(DispatchError::Invalid)?;
    if crate::routes::projects::coordinator_conversation_id(routes, owner, &project)
        .await
        .is_none()
    {
        return Err(DispatchError::NotFound(
            "Owned project coordinator unavailable".into(),
        ));
    }
    if arguments["action"] == "get" {
        if !crate::routes::router::allows_project_follow_up(routes, owner, conversation, tenant)
            .await
        {
            return Err(DispatchError::Conflict(
                "Current owner delegation does not authorize project follow-up".into(),
            ));
        }
        return project_lifecycle(routes, owner, &project).await;
    }
    let action = serde_json::from_value(arguments["action"].clone())
        .map_err(|_| DispatchError::Invalid("Invalid project lifecycle action".into()))?;
    let required = |field: &str, max: usize| {
        arguments[field]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.chars().count() <= max)
            .ok_or_else(|| DispatchError::Invalid(format!("{field} is required")))
    };
    let expected_revision = arguments["expectedRevision"]
        .as_u64()
        .ok_or_else(|| DispatchError::Invalid("expectedRevision is required".into()))?;
    change_project_lifecycle(
        routes,
        owner,
        &project,
        FollowUpChange {
            action,
            expected_revision,
            reason: required("reason", 4096)?,
            command_id: required("idempotencyKey", 256)?,
            delegated: Some(DelegatedFollowUp {
                conversation,
                turn,
                tenant,
                evidence_revision: arguments["evidenceDagRevision"].as_u64(),
            }),
        },
    )
    .await
}

pub(crate) async fn change_project_lifecycle(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    change: FollowUpChange<'_>,
) -> Result<Value, DispatchError> {
    let (
        FollowUpChange {
            action,
            expected_revision,
            reason,
            command_id,
            delegated,
        },
        now_ms,
    ) = (change, now_millis());
    // The receipt is scoped to the project and preserves the original state
    // transition even after a later pause or restore.
    let event_id = format!("lifecycle:{}", sha256_hex(command_id.as_bytes()));
    let actor = delegated.as_ref().map(|source| json!({
        "conversationId": source.conversation, "turnId": source.turn, "evidenceDagRevision": source.evidence_revision,
    })).unwrap_or(json!("owner"));
    let event_input = json!({"fromRevision": expected_revision, "target": action.target(), "reason": reason, "actor": actor});
    let _turn = enter_exclusive(project_queue_key(routes, user_id, project_path)).await;
    let mut stalled_conflicts = 0usize;
    let mut last_conflict_head_rev: Option<i64> = None;
    loop {
        let snapshot = load_snapshot(routes, user_id, project_path).await?;
        if let Some(prev_rev) = last_conflict_head_rev.take() {
            if snapshot.head_revision > prev_rev {
                stalled_conflicts = 0;
            } else {
                stalled_conflicts += 1;
                if stalled_conflicts >= MAX_HEAD_CAS_RETRIES {
                    return Err(DispatchError::Conflict(
                        "A concurrent project update prevented the follow-up change".into(),
                    ));
                }
            }
        }
        if let Some((_version, event)) =
            read_document(routes, user_id, project_path, "lifecycle_events", &event_id).await?
        {
            if event.get("input") != Some(&event_input) {
                return Err(DispatchError::Conflict(
                    "This request key already names a different lifecycle change".into(),
                ));
            }
            return lifecycle_projection(routes, user_id, project_path, &snapshot).await;
        }
        if let Some(source) = &delegated {
            if action == FollowUpAction::Resume
                || !crate::routes::router::allows_project_follow_up(
                    routes,
                    user_id,
                    source.conversation,
                    source.tenant,
                )
                .await
            {
                return Err(DispatchError::Conflict(
                    "Current owner delegation does not authorize this project action".into(),
                ));
            }
            if action == FollowUpAction::Archive {
                let nodes = snapshot.active_nodes();
                if source.evidence_revision != Some(snapshot.dag_revision)
                    || nodes.is_empty()
                    || !nodes
                        .values()
                        .all(|node| matches!(node.state, TaskNodeState::Succeeded { .. }))
                    || !legacy_open_assignments(routes, user_id, project_path)
                        .await?
                        .is_empty()
                    || snapshot.decisions.values().any(|decision| {
                        matches!(decision.state, DecisionLifecycleState::PendingOwner { .. })
                    })
                {
                    return Err(DispatchError::Conflict("Autonomous archival requires a current, fully verified DAG with no open decisions".into()));
                }
            }
        }
        let current = lifecycle_from_state(&snapshot.head_state)?;
        if delegated.is_some()
            && current.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived
            && action != FollowUpAction::Archive
        {
            return Err(DispatchError::Conflict(
                "Restoring archived follow-up requires the owner".into(),
            ));
        }
        if current.revision != expected_revision {
            return Err(DispatchError::Conflict(
                "Project follow-up state changed. Reload it before retrying.".into(),
            ));
        }
        let lifecycle = ProjectLifecycle {
            state: action.target(),
            revision: current.revision.checked_add(1).ok_or_else(|| {
                DispatchError::Conflict("Project lifecycle revision exhausted".into())
            })?,
            reason: reason.to_owned(),
            updated_at_ms: now_ms,
            evidence_turn_id: delegated.as_ref().map(|source| source.turn.to_owned()),
        };
        let mut next = snapshot;
        let mut payload = owner_payload(user_id, project_path);
        payload.insert("expected_revision".into(), json!(next.head_revision));
        next.head_state
            .insert(PROJECT_LIFECYCLE.into(), json!(lifecycle));
        payload.insert("head".into(), json!(next.head_state));
        payload.insert(
            "changes".into(),
            json!([doc_change(
                "lifecycle_events",
                &event_id,
                0,
                json!({"input": event_input, "projectLifecycle": lifecycle, "actor": actor}),
            )?]),
        );
        // The event's unique key plus the head CAS are the durable replay
        // fence. Each retry may carry a different head revision.
        match routes
            .command("project.dispatch.commit", payload, None)
            .await
        {
            Ok(_) => return lifecycle_projection(routes, user_id, project_path, &next).await,
            Err(error) if error.code == "database_conflict" => {
                last_conflict_head_rev = Some(next.head_revision);
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
}
