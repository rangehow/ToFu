#![forbid(unsafe_code)]
//! Production DAG admission and exact-attempt completion on the dispatch head.

use super::*;

pub(crate) async fn admit_dag(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    expected: u64,
    resume_paused: bool,
    reconcile: bool,
    source_directive_id: Option<String>,
    specs: &[NodeInputSpec],
    command_id: &str,
) -> Result<Value, DispatchError> {
    let port = routes.dispatch_effects().ok_or_else(|| {
        DispatchError::Unavailable("Project dispatch requires a resident execution owner".into())
    })?;
    let now = now_millis();
    let revision = expected
        .checked_add(1)
        .ok_or_else(|| DispatchError::Invalid("Invalid DAG revision".into()))?;
    if specs.is_empty()
        || specs.iter().any(|node| {
            node.model
                .as_deref()
                .is_none_or(|model| model.trim().is_empty())
        })
    {
        return Err(DispatchError::Invalid(
            "Supply at least one node and a frozen model for each node".into(),
        ));
    }
    let compiled = compile_dag_plan(revision, source_directive_id.clone(), specs.to_vec())
        .map_err(DispatchError::Invalid)?;
    let id = format!("rev:{revision:08}");
    let issuance = json!({
        "commandId": command_id,
        "revision": revision,
        "specs": specs,
        "resumePaused": resume_paused,
        "reconcile": reconcile,
        "sourceDirectiveId": source_directive_id,
    });
    if let Some((_, prior)) = read_document(routes, owner, project, "dag_revisions", &id).await? {
        if prior.get("issuance") == Some(&issuance) {
            return Ok(json!({"dagRevision": revision, "replayed": true}));
        }
        return Err(DispatchError::Conflict(
            "Active DAG revision changed".into(),
        ));
    }
    let (_, _, report) = commit_dag_transition_with_effects(
        routes,
        owner,
        project,
        Some(port),
        |snapshot| {
            let mut lifecycle = lifecycle_from_state(&snapshot.head_state)?;
            if !lifecycle.admits_new_work() {
                if !resume_paused
                    || lifecycle.state != tofu_project::project_lifecycle::ProjectFollowUp::Paused
                {
                    return Err(DispatchError::Conflict(
                        "Project follow-up is paused or archived".into(),
                    ));
                }
                lifecycle.state = FollowUpAction::Resume.target();
                lifecycle.revision = lifecycle.revision.checked_add(1).ok_or_else(|| {
                    DispatchError::Conflict("Project lifecycle revision exhausted".into())
                })?;
                lifecycle.reason = "Owner resumed and submitted work".into();
                lifecycle.updated_at_ms = now;
                snapshot
                    .head_state
                    .insert(PROJECT_LIFECYCLE.into(), json!(lifecycle));
            }
            if snapshot.dag_revision != expected {
                return Err(DispatchError::Conflict(
                    "Active DAG revision changed".into(),
                ));
            }
            let active = snapshot.active_nodes();
            let has_unsettled = active
                .values()
                .any(|node| !node.state.is_settled_or_poisoned());
            let (nodes, effects) = if has_unsettled {
                if !reconcile {
                    return Err(DispatchError::Conflict(
                        "Active project work is still settling".into(),
                    ));
                }
                reconcile_dag_revision(
                    project,
                    &active,
                    revision,
                    source_directive_id.clone(),
                    specs.to_vec(),
                    usize::MAX,
                    now,
                )
                .map_err(DispatchError::Invalid)?
            } else {
                let mut nodes = compiled.clone();
                let spawns = pump_ready_frontier(project, &mut nodes, usize::MAX, now);
                (
                    nodes,
                    TransitionEffects {
                        spawn_commands: spawns,
                        ..idle()
                    },
                )
            };
            let ids = nodes.keys().cloned().collect();
            snapshot.nodes.extend(nodes);
            snapshot.set_dag_head_with_nodes(revision, 0, ids, now);
            snapshot.head_state.remove(DELIVERED_WAKES_KEY);
            snapshot.extra_changes.push(doc_change(
                "dag_revisions",
                &id,
                0,
                json!({"issuance": issuance}),
            )?);
            Ok(((), effects))
        },
        None,
    )
    .await?;
    Ok(json!({"dagRevision": revision, "effects": report.to_json()}))
}

pub(super) fn idle() -> TransitionEffects {
    TransitionEffects {
        spawn_commands: Vec::new(),
        abort_commands: Vec::new(),
        coordinator_wake: None,
    }
}

pub(super) fn bind_worker_attempts(
    snapshot: &mut DispatchSnapshot,
    effects: &TransitionEffects,
    owner: i64,
) -> Result<(), DispatchError> {
    for spawn in &effects.spawn_commands {
        let Some(node) = snapshot.nodes.get(&spawn.node_id) else {
            continue;
        };
        let TaskNodeState::Admitting { admitted_at_ms, .. } = node.state else {
            continue;
        };
        let attempt = spawn
            .spawn_idempotency_key
            .strip_prefix("spw:")
            .unwrap_or(&spawn.spawn_idempotency_key);
        mark_worker_running(
            &mut snapshot.nodes,
            &spawn.node_id,
            format!("dag-{owner}-{attempt}"),
            attempt.to_owned(),
            admitted_at_ms,
        )
        .map_err(DispatchError::Invalid)?;
    }
    Ok(())
}

pub struct WorkerCompletion<'a> {
    pub dag_revision: u64,
    pub node_id: &'a str,
    pub conversation_id: &'a str,
    pub attempt_id: &'a str,
    pub success: bool,
    pub checkpoint_sha: Option<String>,
    pub detail: &'a str,
}

/// Ingest an exact durable Turn settlement. Duplicate and obsolete attempts
/// leave the current DAG untouched.
pub async fn settle_dag_worker(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    completion: WorkerCompletion<'_>,
) -> Result<(), DispatchError> {
    let WorkerCompletion {
        dag_revision,
        node_id,
        conversation_id,
        attempt_id,
        success,
        checkpoint_sha,
        detail,
    } = completion;
    let now = now_millis();
    let (verify_cmd, _, _) = commit_dag_transition_with_effects(
        routes,
        owner,
        project,
        routes.dispatch_effects(),
        |snapshot| {
            let Some(node) = snapshot.nodes.get(node_id).filter(|node| {
                snapshot.dag_revision == dag_revision && node.dag_revision == dag_revision
            }) else {
                return Ok((None, idle()));
            };
            if !matches!(&node.state, TaskNodeState::Running { worker_conv_id, attempt_id: active, .. }
                if worker_conv_id == conversation_id && active == attempt_id)
            {
                return Ok((None, idle()));
            }
            let write_scopes = node.write_scopes.clone();
            let acceptance_checks = node.acceptance_checks.clone();
            let mut active = snapshot.active_nodes();
            let (verify_cmd, effects) = if success {
                let checks_needed = !acceptance_checks.is_empty() || !write_scopes.is_empty();
                on_worker_code_complete(&mut active, node_id, checkpoint_sha.clone(), now)
                    .map_err(DispatchError::Invalid)?;
                if checks_needed {
                    (
                        Some(VerifyNodeCommand {
                            dag_revision,
                            node_id: node_id.to_owned(),
                            worker_conv_id: conversation_id.to_owned(),
                            checkpoint_sha: checkpoint_sha.clone(),
                            write_scopes,
                            acceptance_checks,
                        }),
                        idle(),
                    )
                } else {
                    (
                        None,
                        on_worker_verified_success(
                            project,
                            dag_revision,
                            &mut active,
                            node_id,
                            conversation_id.into(),
                            None,
                            usize::MAX,
                            now,
                        )
                        .map_err(DispatchError::Invalid)?,
                    )
                }
            } else {
                (
                    None,
                    on_worker_verification_failed(
                        project,
                        dag_revision,
                        &mut active,
                        node_id,
                        "worker_failed".into(),
                        detail.into(),
                        usize::MAX,
                        now,
                    )
                    .map_err(DispatchError::Invalid)?,
                )
            };
            snapshot.nodes.extend(active);
            Ok((verify_cmd, effects))
        },
        None,
    )
    .await?;

    if let Some(cmd) = verify_cmd {
        let auto_outcome = if let Some(port) = routes.dispatch_effects() {
            let project_owned = project.to_owned();
            let cmd_clone = cmd.clone();
            match crate::spawn_blocking(move || port.verify_node(owner, &project_owned, &cmd_clone))
                .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(err)) => {
                    eprintln!(
                        "tofu-front-host: auto-verification error for node {}: {err}",
                        cmd.node_id
                    );
                    None
                }
                Err(err) => {
                    eprintln!(
                        "tofu-front-host: auto-verification task failed for node {}: {err}",
                        cmd.node_id
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(outcome) = auto_outcome {
            let receipt = VerificationReceipt {
                dag_revision: cmd.dag_revision,
                node_id: cmd.node_id,
                worker_conversation_id: cmd.worker_conv_id,
                checkpoint_sha: cmd.checkpoint_sha,
                landed_sha: outcome.landed_sha,
                passed: outcome.passed,
                evidence: outcome.evidence,
            };
            let _ = verify_dag_node(routes, owner, project, receipt).await?;
        } else {
            // No automatic verifier resolved this node (e.g., semantic acceptance
            // checks): wake the Coordinator immediately instead of leaving the
            // node stranded in Verifying.
            let wake_node_id = cmd.node_id.clone();
            let wake_worker = cmd.worker_conv_id.clone();
            let wake_checkpoint = cmd.checkpoint_sha.clone();
            let _ = commit_dag_transition_with_effects(
                routes,
                owner,
                project,
                routes.dispatch_effects(),
                |snapshot| {
                    let still_verifying = snapshot
                        .nodes
                        .get(&wake_node_id)
                        .filter(|node| {
                            node.dag_revision == dag_revision
                                && snapshot.dag_revision == dag_revision
                        })
                        .is_some_and(|node| {
                            matches!(
                                &node.state,
                                TaskNodeState::Verifying {
                                    worker_conv_id,
                                    checkpoint_sha,
                                    ..
                                } if worker_conv_id == &wake_worker
                                    && checkpoint_sha == &wake_checkpoint
                            )
                        });
                    if !still_verifying {
                        return Ok(((), idle()));
                    }
                    Ok((
                        (),
                        TransitionEffects {
                            coordinator_wake: Some(
                                CoordinatorWakeSignal::NodeAwaitingVerification {
                                    dag_revision,
                                    node_id: wake_node_id.clone(),
                                    worker_conv_id: wake_worker.clone(),
                                    checkpoint_sha: wake_checkpoint.clone(),
                                },
                            ),
                            ..idle()
                        },
                    ))
                },
                None,
            )
            .await?;
        }
    }
    Ok(())
}

const PENDING_EFFECTS: &str = "pendingDispatchEffects";

fn pending_ids(head: &Map<String, Value>) -> Vec<String> {
    head.get(PENDING_EFFECTS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Mark quiescent DAGs so the existing tick leaves their documents cold.
pub(super) fn refresh_liveness_index(snapshot: &mut DispatchSnapshot) {
    let revision = snapshot.dag_revision;
    let needs_sweep = !pending_ids(&snapshot.head_state).is_empty()
        || snapshot
            .nodes
            .values()
            .any(|node| node.dag_revision == revision && !node.state.is_settled_or_poisoned())
        || snapshot.decisions.values().any(|decision| {
            decision.expected_dag_revision == revision
                && matches!(decision.state, DecisionLifecycleState::PendingOwner { .. })
        });
    if let Some(index) = snapshot
        .head_state
        .get_mut(DAG_STATE_KEY)
        .and_then(Value::as_object_mut)
        .and_then(|head| head.get_mut("needsSweep"))
    {
        *index = json!(needs_sweep);
    }
}

pub(super) async fn persist_effects(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    next: &mut DispatchSnapshot,
    effects: &TransitionEffects,
) -> Result<(), DispatchError> {
    if effects.spawn_commands.is_empty()
        && effects.abort_commands.is_empty()
        && effects.coordinator_wake.is_none()
    {
        return Ok(());
    }
    let body =
        serde_json::to_value(effects).map_err(|error| DispatchError::Invalid(error.to_string()))?;
    let id = format!("effects:{}", sha256_hex(body.to_string().as_bytes()));
    let mut pending = pending_ids(&next.head_state);
    if pending.contains(&id)
        || read_document(routes, owner, project, "dispatch_effects", &id)
            .await?
            .is_some()
    {
        return Ok(());
    }
    next.extra_changes
        .push(doc_change("dispatch_effects", &id, 0, body)?);
    pending.push(id);
    next.head_state
        .insert(PENDING_EFFECTS.into(), json!(pending));
    Ok(())
}

/// Drain durable intents after a winning head commit, and on the existing
/// recovery tick. Runtime commands carry idempotent identities of their own.
pub(super) async fn replay_effects(
    routes: &NativeRoutes,
    port: Option<Arc<dyn DispatchEffectPort>>,
    owner: i64,
    project: &str,
    snapshot: &DispatchSnapshot,
) -> EffectReport {
    let mut result = EffectReport::default();
    for id in pending_ids(&snapshot.head_state) {
        let body = match read_document(routes, owner, project, "dispatch_effects", &id).await {
            Ok(Some((_, body))) => body,
            Ok(None) => {
                result
                    .errors
                    .push(format!("Pending dispatch effect {id} is missing"));
                break;
            }
            Err(error) => {
                result.errors.push(error.message());
                break;
            }
        };
        let mut effects: TransitionEffects = match serde_json::from_value(body) {
            Ok(effects) => effects,
            Err(error) => {
                result
                    .errors
                    .push(format!("Invalid dispatch effect {id}: {error}"));
                break;
            }
        };
        let mut retired_fault: Option<String> = None;
        let has_open_work = snapshot
            .active_nodes()
            .into_values()
            .any(|node| !node.state.is_terminal())
            || !live_redline_decisions(snapshot, now_millis()).is_empty();
        if effects.coordinator_wake.is_some()
            && !has_open_work
            && lifecycle_from_state(&snapshot.head_state)
                .ok()
                .is_some_and(|lifecycle| {
                    lifecycle.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived
                })
        {
            let fault = format!(
                "coordinator wake (retired): project '{project}' is archived and no longer accepts wakes"
            );
            eprintln!("tofu-front-host: {fault} (effect {id})");
            result.errors.push(fault.clone());
            retired_fault = Some(fault);
            effects.coordinator_wake = None;
        }
        if effects.coordinator_wake.as_ref().is_some_and(|wake| {
            let revision = match wake {
                CoordinatorWakeSignal::DagAllTerminal { dag_revision, .. }
                | CoordinatorWakeSignal::NodeExhaustedRetries { dag_revision, .. }
                | CoordinatorWakeSignal::NodeAwaitingVerification { dag_revision, .. } => {
                    *dag_revision
                }
            };
            revision != snapshot.dag_revision
        }) {
            effects.coordinator_wake = None;
        }
        let active_ids = snapshot.active_node_ids();
        effects.spawn_commands.retain(|spawn| {
            // An old intent may outlive a cancellation, deletion, or watchdog retry.
            // Never respawn nodes absent from the current active DAG revision.
            if !active_ids.is_empty() && !active_ids.contains(&spawn.node_id) {
                return false;
            }
            snapshot.nodes.get(&spawn.node_id).is_some_and(|node| {
                let attempt = spawn
                    .spawn_idempotency_key
                    .strip_prefix("spw:")
                    .unwrap_or(&spawn.spawn_idempotency_key);
                node.dag_revision == spawn.dag_revision
                    && matches!(
                        &node.state,
                        TaskNodeState::Running { attempt_id, .. } if attempt_id == attempt
                    )
            })
        });
        let mut report =
            apply_transition_effects(routes, port.clone(), owner, project, effects).await;
        result.aborted.append(&mut report.aborted);
        result.spawned.append(&mut report.spawned);
        result.wake = report.wake.or(result.wake);
        result.wake_target = report.wake_target.or(result.wake_target);
        let wake_fault = retired_fault.or(report.retired_wake_fault.take());
        if wake_fault.is_some() {
            result.retired_wake_fault = wake_fault.clone();
        }
        if !report.errors.is_empty() {
            result.errors.append(&mut report.errors);
        }
        if report.has_retryable_errors {
            result.has_retryable_errors = true;
            continue;
        }
        let fault_for_head = wake_fault.clone();
        let effect_id_for_head = id.clone();
        let ack = commit_dag_transition_with_cas(
            routes,
            owner,
            project,
            |current| {
                let mut pending = pending_ids(&current.head_state);
                pending.retain(|entry| entry != &id);
                current
                    .head_state
                    .insert(PENDING_EFFECTS.into(), json!(pending));
                if let Some(fault) = &fault_for_head {
                    current.head_state.insert(
                        "lastCoordinatorWakeFault".into(),
                        json!({
                            "effectId": effect_id_for_head,
                            "error": fault,
                            "retiredAtMs": now_millis(),
                        }),
                    );
                }
                Ok(())
            },
            None,
        )
        .await;
        if let Err(error) = ack {
            result.errors.push(error.message());
            continue;
        }
    }
    result
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct VerificationReceipt {
    pub dag_revision: u64,
    pub node_id: String,
    pub worker_conversation_id: String,
    pub checkpoint_sha: Option<String>,
    pub landed_sha: Option<String>,
    pub passed: bool,
    pub evidence: String,
}

pub(crate) async fn verify_dag_node(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    receipt: VerificationReceipt,
) -> Result<Value, DispatchError> {
    if receipt.evidence.trim().is_empty() || receipt.evidence.chars().count() > 4096 {
        return Err(DispatchError::Invalid(
            "Verification evidence is required".into(),
        ));
    }
    if receipt.passed {
        match (&receipt.checkpoint_sha, &receipt.landed_sha) {
            (Some(checkpoint), Some(landed)) => {
                let valid_hash = |value: &str| {
                    matches!(value.len(), 40 | 64)
                        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                };
                if !valid_hash(checkpoint) || !valid_hash(landed) {
                    return Err(DispatchError::Invalid(
                        "Git proofs must be full object ids".into(),
                    ));
                }
                let project = project.to_owned();
                let checkpoint = checkpoint.clone();
                let landed = landed.clone();
                let reachable = crate::spawn_blocking(move || {
                    let timeout = std::time::Duration::from_secs(
                        crate::routes::update::VERSION_READ_TIMEOUT_SECS,
                    );
                    [(&checkpoint, landed.as_str()), (&landed, "HEAD")]
                        .iter()
                        .all(|(sha, tip)| {
                            let mut cmd = std::process::Command::new("git");
                            cmd.current_dir(&project).args([
                                "merge-base",
                                "--is-ancestor",
                                "--",
                                sha.as_str(),
                                tip,
                            ]);
                            crate::routes::update::run_command_bounded(
                                &mut cmd,
                                timeout,
                                "project_dispatch_service::git_merge_base",
                            )
                            .is_some_and(|output| output.status.success())
                        })
                })
                .await
                .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
                if !reachable {
                    return Err(DispatchError::Conflict(
                        "Worker checkpoint has not landed in this project".into(),
                    ));
                }
            }
            (None, None) => {}
            _ => {
                return Err(DispatchError::Invalid(
                    "Provide both checkpoint and landed commit".into(),
                ))
            }
        }
    }
    let now = now_millis();
    let (_, _, report) = commit_dag_transition_with_effects(routes, owner, project, routes.dispatch_effects(), |snapshot| {
        let node = snapshot.nodes.get(&receipt.node_id)
            .filter(|node| node.dag_revision == receipt.dag_revision && snapshot.dag_revision == receipt.dag_revision)
            .ok_or_else(|| DispatchError::Conflict("The verification targets an obsolete node".into()))?;
        if !matches!(&node.state, TaskNodeState::Verifying { worker_conv_id, checkpoint_sha, .. }
            if worker_conv_id == &receipt.worker_conversation_id && checkpoint_sha == &receipt.checkpoint_sha)
        {
            return Err(DispatchError::Conflict("The verification targets a different worker or checkpoint".into()));
        }
        if receipt.passed && !node.write_scopes.is_empty() && receipt.landed_sha.is_none() {
            return Err(DispatchError::Invalid("Writable work requires a landed checkpoint".into()));
        }
        let mut active = snapshot.active_nodes();
        let effects = if receipt.passed {
            on_worker_verified_success(project, receipt.dag_revision, &mut active, &receipt.node_id,
                receipt.worker_conversation_id.clone(), receipt.landed_sha.clone(), usize::MAX, now)
                .map_err(DispatchError::Invalid)?
        } else {
            on_worker_verification_failed(project, receipt.dag_revision, &mut active, &receipt.node_id,
                "verification_failed".into(), receipt.evidence.clone(), usize::MAX, now)
                .map_err(DispatchError::Invalid)?
        };
        let mut next = active.remove(&receipt.node_id).ok_or_else(|| {
            DispatchError::Conflict("The verified node is no longer active".into())
        })?;
        if let TaskNodeState::Succeeded { note, .. } = &mut next.state {
            *note = Some(receipt.evidence.clone());
        }
        snapshot.nodes.extend(active);
        snapshot.nodes.insert(receipt.node_id.clone(), next);
        Ok(((), effects))
    }, None).await?;
    Ok(report.to_json())
}
