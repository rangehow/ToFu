//! Active-project DAG liveness sweep and multi-owner sweeper loops.

use super::*;

// ── Background sweep ───────────────────────────────────────────────────────

pub(super) fn resolution_from_fallback(decision: &StoredRedlineDecision) -> RedlineNodeResolution {
    match &decision.timeout_fallback {
        TimeoutFallbackAction::SkipAsSafeNoop { fallback_note } => {
            RedlineNodeResolution::SkipAsSafeNoop {
                fallback_note: fallback_note.clone(),
            }
        }
        TimeoutFallbackAction::ApplyConservativeOption { option_id } => {
            let label = decision
                .options
                .iter()
                .find(|option| &option.option_id == option_id)
                .map(|option| option.label.clone())
                .unwrap_or_else(|| option_id.clone());
            RedlineNodeResolution::ProceedWithOption {
                chosen_label: label,
            }
        }
        TimeoutFallbackAction::CancelHighRiskBranch { reason } => {
            RedlineNodeResolution::CancelHighRiskBranch {
                reason: reason.clone(),
            }
        }
    }
}

pub(super) async fn sweep_project(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<bool, DispatchError> {
    let Some(port) = port else {
        return Err(DispatchError::Unavailable(
            "dispatch_effect_port_unavailable: the DAG liveness sweep resumes workers, which              needs the resident execution owner"
                .to_owned(),
        ));
    };
    let snapshot = load_snapshot(routes, user_id, project_path).await?;
    let mut live = BTreeSet::new();
    for node in snapshot.active_nodes().into_values() {
        let TaskNodeState::Running {
            worker_conv_id,
            attempt_id,
            ..
        } = &node.state
        else {
            continue;
        };
        // Probe EVERY running node (not only expired leases) so split-process
        // workers running inside `tofu-engine serve` settle immediately upon
        // completion while `sweep_stalled_workers` still enforces lease expiry.
        let probe_port = Arc::clone(&port);
        let worker = worker_conv_id.clone();
        let probe = crate::spawn_blocking(move || probe_port.probe_worker(user_id, &worker))
            .await
            .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
        match probe {
            Ok(WorkerProbe::Active) => {
                live.insert(attempt_id.clone());
            }
            Ok(WorkerProbe::Settled {
                success,
                detail,
                checkpoint_sha,
            }) => {
                let checkpoint_needed = !node.write_scopes.is_empty();
                let effective_success = success && (!checkpoint_needed || checkpoint_sha.is_some());
                let detail_msg = if success && checkpoint_needed && checkpoint_sha.is_none() {
                    "Recovered terminal Turn has no scoped checkpoint receipt"
                } else {
                    &detail
                };
                settle_dag_worker(
                    routes,
                    user_id,
                    project_path,
                    WorkerCompletion {
                        dag_revision: node.dag_revision,
                        node_id: &node.node_id,
                        conversation_id: worker_conv_id,
                        attempt_id,
                        success: effective_success,
                        checkpoint_sha,
                        detail: detail_msg,
                    },
                )
                .await?;
            }
            Ok(WorkerProbe::Stalled | WorkerProbe::Unknown) => {}
            Err(error) => {
                // Never exempt an expired-lease worker on probe failure: log and
                // let the lease sweeper evaluate its durable deadline.
                eprintln!(
                    "tofu-front-host: probe_worker failed for node {} ({worker_conv_id}): {error}",
                    node.node_id
                );
            }
        }
    }
    let (changed, _snapshot, _effect_report) = commit_dag_transition_with_effects(
        routes,
        user_id,
        project_path,
        Some(Arc::clone(&port)),
        |snapshot| {
            let context = project_liveness_context(snapshot);
            let mut contexts = BTreeMap::new();
            contexts.insert(project_path.to_owned(), context);
            let transitioned =
                sweep_stale_and_expired_decisions(&mut snapshot.decisions, &contexts, now_ms);
            let mut applied = 0usize;
            let mut fallback_spawns = Vec::new();
            for decision in &transitioned {
                if let DecisionLifecycleState::AutoResolvedOnTimeout { .. } = decision.state {
                    let slots = usize::MAX;
                    let mut active = snapshot.active_nodes();
                    if active
                        .get(&decision.task_node_id)
                        .is_some_and(|node| node.state.is_terminal())
                    {
                        // Settled nodes are absorbing (e.g., an earlier expired decision in
                        // the same sweep or an owner cancellation already settled this node).
                        applied += 1;
                        continue;
                    }
                    let effects = apply_redline_resolution_to_dag(
                        project_path,
                        snapshot.dag_revision,
                        &mut active,
                        &decision.task_node_id,
                        resolution_from_fallback(decision),
                        slots,
                        now_ms,
                    )
                    .map_err(|error| {
                        DispatchError::Invalid(format!("timeout fallback failed: {error}"))
                    })?;
                    snapshot.nodes.extend(active);
                    fallback_spawns.extend(effects.spawn_commands);
                    applied += 1;
                }
            }
            let before = snapshot.active_nodes();
            let mut active = before.clone();
            // Renew the durable lease of every attempt the execution owner still
            // reports live, and record the forward progress it proves. The lease
            // used to advance only on a tool step, so a worker that thought,
            // generated, or wrote a long report for longer than the three-minute
            // TTL lost its lease mid-work and was aborted with an empty answer.
            // Executor liveness (a streamed step, the durable worker-job
            // heartbeat, or a live-turn probe) renews the lease, but only real
            // output moves the progress fingerprint: a wedged turn keeps its
            // claim healthy through `HeartbeatGuard` while producing nothing.
            let progressing: Vec<(String, String)> = active
                .values()
                .filter_map(|node| match &node.state {
                    TaskNodeState::Running {
                        attempt_id,
                        worker_conv_id,
                        ..
                    } if live.contains(attempt_id) => {
                        Some((node.node_id.clone(), worker_conv_id.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (node_id, conversation_id) in progressing {
                let assistant_units = port
                    .worker_progress(user_id, &conversation_id)
                    .map_or(0, |progress| progress.assistant_units);
                if let Err(error) =
                    record_worker_progress(&mut active, &node_id, assistant_units, now_ms)
                {
                    eprintln!(
                        "tofu-front-host: lease renewal failed for node {node_id}: {error}"
                    );
                }
            }
            let mut eligible: BTreeMap<String, DagTaskNode> = active
                .iter()
                .filter(|(_, node)| {
                    // A live durable claim exempts the node from the lease
                    // deadline, but never from the no-progress budget: that is
                    // the one death mode a healthy heartbeat cannot hide.
                    !matches!(&node.state, TaskNodeState::Running { attempt_id, .. } if live.contains(attempt_id))
                        || worker_exceeded_no_progress_budget(node, now_ms)
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let stalled = sweep_stalled_workers(&mut eligible, now_ms);
            active.extend(eligible);
            if !stalled.permanently_failed_node_ids.is_empty()
                || !stalled.requeued_node_ids.is_empty()
            {
                refresh_dependency_blockers(&mut active);
            }
            let mut abort_commands = Vec::new();
            for conversation_id in &stalled.abort_conv_ids {
                if let Some(node) = before.values().find(|node| {
                    matches!(
                        &node.state,
                        TaskNodeState::Running { worker_conv_id, .. }
                            | TaskNodeState::Verifying { worker_conv_id, .. }
                            if worker_conv_id == conversation_id
                    )
                }) {
                    let reason = if stalled.no_progress_node_ids.contains(&node.node_id) {
                        format!(
                            "Worker made no forward progress for {}s while its claim stayed live; watchdog recovered the node",
                            WORKER_NO_PROGRESS_BUDGET_MS / 1000
                        )
                    } else {
                        "Worker lease or verification stalled; watchdog recovered the node"
                            .to_owned()
                    };
                    abort_commands.push(AbortWorkerCommand {
                        node_id: node.node_id.clone(),
                        worker_conv_id: conversation_id.clone(),
                        reason,
                    });
                }
            }
            let changed = !transitioned.is_empty()
                || applied > 0
                || !stalled.requeued_node_ids.is_empty()
                || !stalled.permanently_failed_node_ids.is_empty();
            let slots = usize::MAX;
            fallback_spawns.extend(pump_ready_frontier(project_path, &mut active, slots, now_ms));
            snapshot.nodes.extend(active.clone());
            let spawn_commands = fallback_spawns;
            let coordinator_wake = if !stalled.permanently_failed_node_ids.is_empty() {
                let joined = stalled.permanently_failed_node_ids.join(",");
                let summary = if stalled.permanently_failed_node_ids.len() == 1 {
                    "Worker lease stalled and exhausted its retries".to_owned()
                } else {
                    format!(
                        "Multiple stalled nodes exhausted retries: {}",
                        stalled.permanently_failed_node_ids.join(", ")
                    )
                };
                Some(CoordinatorWakeSignal::NodeExhaustedRetries {
                    dag_revision: snapshot.dag_revision,
                    failed_node_id: joined,
                    error_summary: summary,
                })
            } else if changed {
                evaluate_coordinator_wake_if_settled(snapshot.dag_revision, &active)
            } else {
                None
            };
            Ok((
                changed,
                TransitionEffects {
                    spawn_commands,
                    abort_commands,
                    coordinator_wake,
                },
            ))
        },
        None,
    )
    .await?;
    Ok(changed)
}

/// Sweep every owned project that has a published DAG head. Returns the number
/// of projects whose durable state changed.
pub async fn sweep_active_projects(
    routes: &NativeRoutes,
    user_id: i64,
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Result<usize, DispatchError> {
    let mut projects = Vec::new();
    let mut after_key = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        payload.insert("limit".to_owned(), Value::from(PAGE_ROWS as i64));
        let page = routes.query("project.dispatch.projects", payload).await?;
        let Some(entries) = page.as_array() else {
            return Err(DispatchError::Invalid(
                "Invalid project dispatch project page".into(),
            ));
        };
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            let path = entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|head| head.get("projectPath"))
                .and_then(Value::as_str);
            let has_dag = entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|head| head.get("state"))
                .and_then(Value::as_object)
                .and_then(|state| state.get(DAG_STATE_KEY))
                .is_some_and(|dag| dag["needsSweep"] != false);
            if let (Some(path), true) = (path, has_dag) {
                projects.push(path.to_owned());
            }
        }
        let last = entries
            .last()
            .and_then(|entry| entry.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if last.is_empty() || last == after_key {
            break;
        }
        after_key = last.to_owned();
        if entries.len() < PAGE_ROWS {
            break;
        }
    }

    let mut changed = 0usize;
    for project_path in projects {
        match sweep_project(routes, user_id, &project_path, port.clone(), now_ms).await {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(error) => {
                // Isolate per-project corruption/conflict so one bad project
                // never starves liveness sweeps for remaining projects.
                eprintln!(
                    "tofu-front-host: project dispatch sweep error for {project_path}: {}",
                    error.message()
                );
            }
        }
    }
    Ok(changed)
}

pub(super) fn extract_active_owner_id(row: &Value) -> Option<u64> {
    row.get("owner_user_id")
        .or_else(|| row.get("ownerUserId"))
        .or_else(|| row.get("user_id"))
        .or_else(|| row.get("id"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
}

/// Enumerate active positive owner IDs from the storage owner directory
/// (`tenant.user.list`), keeping `primary_owner_id` first and falling back
/// seamlessly to that single owner in single-user mode with zero extra
/// overhead.
pub async fn enumerate_active_owners(
    routes: &NativeRoutes,
    primary_owner_id: Option<u64>,
    uses_sql_sidecar: bool,
) -> Vec<u64> {
    const PAGE_LIMIT: usize = 500;
    let mut owners = Vec::new();
    if let Some(primary) = primary_owner_id.filter(|&id| id > 0) {
        owners.push(primary);
    }
    let mut offset = 0usize;
    loop {
        let mut payload = Map::new();
        payload.insert("limit".to_owned(), json!(PAGE_LIMIT));
        payload.insert("offset".to_owned(), json!(offset));
        payload.insert("status".to_owned(), json!("active"));
        if uses_sql_sidecar {
            let Some(primary) = primary_owner_id.filter(|&id| id > 0) else {
                break;
            };
            payload.insert("user_id".to_owned(), json!(primary));
            payload.insert(
                tofu_contracts::account_read::ADMIN_USER_SCOPE_FIELD.to_owned(),
                json!(tofu_contracts::account_read::AccountReadScope {
                    owner_user_id: primary,
                    access: tofu_contracts::account_read::AccountReadAccess::Admin,
                }),
            );
        }
        let Ok(Value::Array(rows)) = routes
            .query(tofu_contracts::account_read::ADMIN_USER_LIST, payload)
            .await
        else {
            break;
        };
        let count = rows.len();
        for row in &rows {
            if let Some(uid) = extract_active_owner_id(row) {
                if !owners.contains(&uid) {
                    owners.push(uid);
                }
            }
        }
        if count < PAGE_LIMIT {
            break;
        }
        offset = offset.saturating_add(count);
    }
    owners
}

/// Sweep active project dispatch state across multiple owners with strict
/// per-owner isolation so one owner's error never starves another owner.
pub async fn sweep_active_projects_for_owners(
    routes: &NativeRoutes,
    owners: &[i64],
    port: Option<Arc<dyn DispatchEffectPort>>,
    now_ms: i64,
) -> Vec<(i64, Result<usize, DispatchError>)> {
    let mut outcomes = Vec::with_capacity(owners.len());
    for &owner in owners {
        let outcome = sweep_active_projects(routes, owner, port.clone(), now_ms).await;
        outcomes.push((owner, outcome));
    }
    outcomes
}

/// Spawn the 15 s background liveness Tick for a single owner.
pub fn spawn_sweeper(
    routes: std::sync::Arc<NativeRoutes>,
    user_id: i64,
) -> tokio::task::JoinHandle<()> {
    spawn_multi_owner_sweeper(routes, move || async move { vec![user_id] })
}

/// Spawn the 15 s background liveness Tick across every active owner discovered
/// by `enumerate_owners`. In single-user mode (`owners = [primary]`), runs one
/// sweep pass with zero extra tasks.
pub fn spawn_multi_owner_sweeper<F, Fut>(
    routes: std::sync::Arc<NativeRoutes>,
    enumerate_owners: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<i64>> + Send,
{
    // Without a resident execution owner a sweep could only mutate DAG state
    // it cannot execute. The composition attaches the port; the foundation
    // front host stays quiet instead of churning retries every Tick.
    let Some(port) = routes.dispatch_effects() else {
        return crate::spawn_task(async {});
    };
    crate::spawn_task(async move {
        let mut ticker = tokio::time::interval(DISPATCH_SWEEP_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let owners = enumerate_owners().await;
            let now = now_millis();
            sweep_owners_tick(&routes, &owners, &port, now).await;
        }
    })
}

/// One liveness tick over every active owner: DAG sweep, due scheduler claim
/// (which spawns execution off-tick), then the stall reaper. A slow due task
/// must never hold this sequential owner walk.
pub(super) async fn sweep_owners_tick(
    routes: &Arc<NativeRoutes>,
    owners: &[i64],
    port: &Arc<dyn DispatchEffectPort>,
    now: i64,
) {
    for &owner_id in owners {
        if let Err(error) = sweep_active_projects(routes, owner_id, Some(port.clone()), now).await {
            // Liveness must survive one owner/project's corruption; the
            // next Tick retries every owner from its durable state.
            eprintln!(
                "tofu-front-host: project dispatch sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) = sweep_due_router_scheduler_tasks(routes, owner_id, port.clone()).await {
            eprintln!(
                "tofu-front-host: router scheduler sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) =
            worker_stall::sweep_stalled_worker_attempts(routes, owner_id, port.clone(), now).await
        {
            eprintln!(
                "tofu-front-host: stalled worker attempt sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
        if let Err(error) =
            empty_retry::sweep_empty_settled_worker_retries(routes, owner_id, port.clone(), now)
                .await
        {
            eprintln!(
                "tofu-front-host: empty worker settlement retry sweep failed for owner {owner_id}: {}",
                error.message()
            );
        }
    }
}
