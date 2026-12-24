//! Topology-board projections and owner decision/memo/directive mutations.

use super::*;

// ── Projections ────────────────────────────────────────────────────────────

pub(super) fn terminal_node_ids(nodes: &BTreeMap<String, DagTaskNode>) -> BTreeSet<String> {
    nodes
        .values()
        .filter(|node| node.state.is_terminal())
        .map(|node| node.node_id.clone())
        .collect()
}

/// Deterministic fingerprint of the project's durable execution context. L1
/// proposals bind their redline card to this value; the sweeper invalidates a
/// card when the fingerprint no longer matches (nodes added/removed/spec-
/// changed or the active directive set changed).
pub fn project_context_sha256(snapshot: &DispatchSnapshot) -> String {
    compute_project_context_sha256(snapshot.dag_revision, &snapshot.nodes)
}

/// Live redline cards for the Studio inbox. A card is live only while it is
/// `PendingOwner`, unexpired, still on the current DAG revision, still bound to
/// the current context fingerprint, and its node is not terminal. This is a
/// read-time projection of the same rules the sweeper persists, so the UI
/// never renders a zombie question between ticks.
pub fn live_redline_decisions(
    snapshot: &DispatchSnapshot,
    now_ms: i64,
) -> Vec<StoredRedlineDecision> {
    let terminals = terminal_node_ids(&snapshot.nodes);
    let context = project_context_sha256(snapshot);
    pending_owner_decisions(&snapshot.decisions, now_ms)
        .into_iter()
        .filter(|decision| decision.expected_dag_revision == snapshot.dag_revision)
        .filter(|decision| decision.context_sha256 == context)
        // A retired node (including one cancelled by a revoked directive) has
        // no live branch to decide any more.
        .filter(|decision| snapshot.nodes.contains_key(&decision.task_node_id))
        .filter(|decision| !terminals.contains(&decision.task_node_id))
        .cloned()
        .collect()
}

pub(super) fn project_liveness_context(snapshot: &DispatchSnapshot) -> ProjectLivenessContext {
    // Directive revocation is expressed per node: the revoke commit cancels
    // the directive's nodes in the same transaction, so the node-terminal rule
    // retires exactly those cards. A project-wide "some directive was revoked"
    // flag would over-invalidate unrelated cards.
    ProjectLivenessContext {
        current_dag_revision: snapshot.dag_revision,
        context_sha256: project_context_sha256(snapshot),
        revoked_current_directive: false,
        terminal_node_ids: terminal_node_ids(&snapshot.nodes),
    }
}

pub(super) fn board_value(snapshot: &DispatchSnapshot) -> Value {
    let active = snapshot.active_nodes();
    let slots = if snapshot.max_parallel_slots == 0 {
        active.len().max(1)
    } else {
        snapshot.max_parallel_slots
    };
    let board = build_topology_board_snapshot(snapshot.dag_revision, &active, slots);
    serde_json::to_value(&board).unwrap_or(Value::Null)
}

/// `GET /api/v4/projects/topology-board`.
pub async fn topology_board(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let snapshot = load_snapshot(routes, user_id, project_path).await?;
    let mut recent: Vec<&ScopedDirective> = snapshot.directives.values().collect();
    recent.sort_by(|left, right| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| left.directive_id.cmp(&right.directive_id))
    });
    let recent: Vec<&ScopedDirective> = recent
        .into_iter()
        .filter(|directive| directive.revoked_at_ms.is_none())
        .take(RECENT_DIRECTIVE_ROWS)
        .collect();
    let active_memos: Vec<&OptimisticDecisionMemo> = snapshot
        .memos
        .values()
        .filter(|memo| {
            matches!(
                memo.status,
                tofu_channels_router::router::decision_gate::MemoStatus::ActiveDefaultApplied
            )
        })
        .collect();
    Ok(json!({
        "topology": board_value(&snapshot),
        "activeRedlineInbox": live_redline_decisions(&snapshot, now_ms),
        "optimisticMemos": active_memos,
        "recentDirectives": recent,
        "projectPath": project_path,
        "dagRevision": snapshot.dag_revision,
        "contextSha256": project_context_sha256(&snapshot),
    }))
}

// ── Owner mutations ────────────────────────────────────────────────────────

pub(super) fn resolution_for_option(
    decision: &StoredRedlineDecision,
    chosen_option_id: &str,
) -> Result<RedlineNodeResolution, DispatchError> {
    let option = decision
        .options
        .iter()
        .find(|option| option.option_id == chosen_option_id)
        .ok_or_else(|| {
            DispatchError::Invalid(format!(
                "Option '{chosen_option_id}' is not valid for decision '{}'",
                decision.decision_id
            ))
        })?;
    Ok(RedlineNodeResolution::ProceedWithOption {
        chosen_label: option.label.clone(),
    })
}

/// `POST /api/v4/projects/decisions/{decision_id}/resolve`.
pub async fn resolve_decision(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    decision_id: &str,
    chosen_option_id: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: resolving a redline resumes DAG workers, which              needs the resident execution owner"
                .to_owned(),
        ));
    };
    let decision_id = decision_id.to_owned();
    let chosen = chosen_option_id.to_owned();
    let (decision, snapshot, effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(port),
        |snapshot| {
            if snapshot.decisions.contains_key(&decision_id)
                && !live_redline_decisions(snapshot, now_ms)
                    .iter()
                    .any(|card| card.decision_id == decision_id)
            {
                return Err(DispatchError::Conflict(
                    "The decision is no longer live in this project revision".into(),
                ));
            }
            let decision =
                resolve_redline_by_owner(&mut snapshot.decisions, &decision_id, &chosen, now_ms)
                    .map_err(|error| {
                        if error.contains("not found") {
                            DispatchError::NotFound(error)
                        } else if error.contains("no longer pending") || error.contains("expired") {
                            DispatchError::Conflict(error)
                        } else {
                            DispatchError::Invalid(error)
                        }
                    })?;
            let resolution = resolution_for_option(&decision, &chosen)?;
            let slots = usize::MAX;
            let effects = apply_redline_resolution_to_dag(
                project_path,
                snapshot.dag_revision,
                &mut snapshot.nodes,
                &decision.task_node_id,
                resolution,
                slots,
                now_ms,
            )
            .map_err(|error| DispatchError::Invalid(format!("DAG resolution failed: {error}")))?;
            Ok((decision, effects))
        },
        None,
    )
    .await?;
    Ok(json!({
        "decision": decision,
        "effects": effect_report.to_json(),
        "topology": board_value(&snapshot),
        "projectPath": project_path,
    }))
}

/// `POST /api/v4/projects/memos/{memo_id}/rework`.
pub async fn rework_memo(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    memo_id: &str,
    chosen_option_id: &str,
    source_router_conv_id: String,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let memo_id = memo_id.to_owned();
    let chosen = chosen_option_id.to_owned();
    let (directive, snapshot, _effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        port,
        |snapshot| {
            if !lifecycle_from_state(&snapshot.head_state)?.admits_new_work() {
                return Err(DispatchError::Conflict(
                    "Restore project follow-up before requesting rework".into(),
                ));
            }
            let directive = trigger_optimistic_memo_rework(
                &mut snapshot.memos,
                &memo_id,
                &chosen,
                source_router_conv_id.clone(),
                now_ms,
            )
            .map_err(|error| {
                if error.contains("not found") {
                    DispatchError::NotFound(error)
                } else {
                    DispatchError::Conflict(error)
                }
            })?;
            snapshot
                .directives
                .insert(directive.directive_id.clone(), directive.clone());
            Ok((
                directive,
                TransitionEffects {
                    spawn_commands: Vec::new(),
                    abort_commands: Vec::new(),
                    coordinator_wake: None,
                },
            ))
        },
        None,
    )
    .await?;
    Ok(json!({
        "directive": directive,
        "memo": snapshot.memos.get(memo_id.as_str()),
        "projectPath": project_path,
    }))
}

/// `POST /api/v4/projects/directives/{directive_id}/revoke`.
pub async fn revoke_directive(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    directive_id: &str,
    reason: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: revoking a directive cancels and re-pumps its              nodes, which needs the resident execution owner"
                .to_owned(),
        ));
    };
    let directive_id = directive_id.to_owned();
    let reason = reason.to_owned();
    let (receipt, snapshot, effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(port),
        |snapshot| {
            let directive = snapshot.directives.get_mut(&directive_id).ok_or_else(|| {
                DispatchError::NotFound(format!("Directive '{directive_id}' not found in project"))
            })?;
            let receipt = mark_directive_revoked(directive, &reason, now_ms)
                .map_err(DispatchError::Invalid)?;
            let slots = usize::MAX;
            let effects = cancel_directive_subtree(
                project_path,
                snapshot.dag_revision,
                &mut snapshot.nodes,
                &directive_id,
                &reason,
                slots,
                now_ms,
            );
            Ok((receipt, effects))
        },
        None,
    )
    .await?;
    Ok(json!({
        "receipt": receipt,
        "effects": effect_report.to_json(),
        "directive": snapshot.directives.get(directive_id.as_str()),
        "topology": board_value(&snapshot),
        "projectPath": project_path,
    }))
}
