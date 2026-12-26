//! Per-(owner, project) serialized coalescing CAS mutation coordinator.

use super::*;

// ── Per-(owner, project) serialized coalescing mutation coordinator ────────

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ProjectQueueKey {
    routes_addr: usize,
    user_id: i64,
    project_path: String,
}

pub(super) fn project_queue_key(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
) -> ProjectQueueKey {
    ProjectQueueKey {
        routes_addr: std::ptr::from_ref(routes) as usize,
        user_id,
        project_path: project_path.to_owned(),
    }
}

pub(super) enum FollowerStep {
    Apply {
        working: Arc<StdMutex<DispatchSnapshot>>,
        batch_effects: Arc<StdMutex<Vec<TransitionEffects>>>,
        ack: tokio::sync::oneshot::Sender<bool>,
    },
    Committed(Box<DispatchSnapshot>),
    Failed(DispatchError),
    RetryQueue,
}

pub(super) struct FollowerTicket {
    step_tx: tokio::sync::mpsc::UnboundedSender<FollowerStep>,
}

pub(super) enum TurnGrant {
    Lead,
    Join(tokio::sync::mpsc::UnboundedReceiver<FollowerStep>),
}

pub(super) enum WaiterEntry {
    Coalesceable {
        wake: tokio::sync::oneshot::Sender<TurnGrant>,
    },
    Exclusive {
        wake: tokio::sync::oneshot::Sender<()>,
    },
}

#[derive(Default)]
pub(super) struct ProjectQueue {
    active: bool,
    accepting_followers: bool,
    current_batch_followers: Vec<FollowerTicket>,
    waiters: VecDeque<WaiterEntry>,
}

pub(super) fn project_queues() -> &'static StdMutex<HashMap<ProjectQueueKey, ProjectQueue>> {
    static QUEUES: OnceLock<StdMutex<HashMap<ProjectQueueKey, ProjectQueue>>> = OnceLock::new();
    QUEUES.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub(super) struct LeaderGuard {
    key: ProjectQueueKey,
    active: bool,
    followers: Vec<FollowerTicket>,
    commit_started: bool,
}

impl LeaderGuard {
    fn new(key: ProjectQueueKey) -> Self {
        Self {
            key,
            active: true,
            followers: Vec::new(),
            commit_started: false,
        }
    }

    fn close_admission(&mut self) {
        let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = map.get_mut(&self.key) {
            queue.accepting_followers = false;
            self.followers.append(&mut queue.current_batch_followers);
        }
    }

    fn broadcast_committed(&mut self, snapshot: &DispatchSnapshot) {
        for follower in self.followers.drain(..) {
            let _ = follower
                .step_tx
                .send(FollowerStep::Committed(Box::new(snapshot.clone())));
        }
    }

    fn broadcast_failed(&mut self, error: &DispatchError) {
        for follower in self.followers.drain(..) {
            let _ = follower.step_tx.send(FollowerStep::Failed(error.clone()));
        }
    }
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let orphaned = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let mut orphaned = std::mem::take(&mut self.followers);
            if let Some(queue) = map.get_mut(&self.key) {
                queue.accepting_followers = false;
                orphaned.append(&mut queue.current_batch_followers);
                handoff_next_turn(queue);
                if !queue.active
                    && queue.waiters.is_empty()
                    && queue.current_batch_followers.is_empty()
                {
                    map.remove(&self.key);
                }
            }
            orphaned
        };
        for follower in orphaned {
            let step = if self.commit_started {
                FollowerStep::Failed(DispatchError::Conflict(
                    "Concurrent project dispatch commit interrupted".into(),
                ))
            } else {
                FollowerStep::RetryQueue
            };
            let _ = follower.step_tx.send(step);
        }
    }
}

pub(super) struct ExclusiveGuard {
    key: ProjectQueueKey,
}

impl Drop for ExclusiveGuard {
    fn drop(&mut self) {
        let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = map.get_mut(&self.key) {
            queue.accepting_followers = false;
            handoff_next_turn(queue);
            if !queue.active && queue.waiters.is_empty() && queue.current_batch_followers.is_empty()
            {
                map.remove(&self.key);
            }
        }
    }
}

/// Hand off ownership of `queue` to the next live waiter in strict FIFO order.
/// When the next live waiter is coalesceable, immediately coalesce all
/// consecutive waiting coalesceable callers behind it into the same batch.
pub(super) fn handoff_next_turn(queue: &mut ProjectQueue) {
    while let Some(waiter) = queue.waiters.pop_front() {
        match waiter {
            WaiterEntry::Exclusive { wake } => {
                if wake.send(()).is_ok() {
                    queue.active = true;
                    queue.accepting_followers = false;
                    return;
                }
            }
            WaiterEntry::Coalesceable { wake } => {
                if wake.send(TurnGrant::Lead).is_ok() {
                    queue.active = true;
                    queue.accepting_followers = true;
                    while matches!(
                        queue.waiters.front(),
                        Some(WaiterEntry::Coalesceable { .. })
                    ) {
                        let Some(WaiterEntry::Coalesceable { wake: peer_wake }) =
                            queue.waiters.pop_front()
                        else {
                            break;
                        };
                        let (step_tx, step_rx) = tokio::sync::mpsc::unbounded_channel();
                        if peer_wake.send(TurnGrant::Join(step_rx)).is_ok() {
                            queue
                                .current_batch_followers
                                .push(FollowerTicket { step_tx });
                        }
                    }
                    return;
                }
            }
        }
    }
    queue.active = false;
    queue.accepting_followers = false;
}

pub(super) enum CoalesceRole {
    Leader(LeaderGuard),
    Follower(tokio::sync::mpsc::UnboundedReceiver<FollowerStep>),
}

pub(super) async fn enter_coalesceable(key: ProjectQueueKey) -> CoalesceRole {
    loop {
        let pending_rx = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let queue = map.entry(key.clone()).or_default();
            if !queue.active {
                queue.active = true;
                queue.accepting_followers = true;
                return CoalesceRole::Leader(LeaderGuard::new(key));
            }
            if queue.accepting_followers {
                let (step_tx, step_rx) = tokio::sync::mpsc::unbounded_channel();
                queue
                    .current_batch_followers
                    .push(FollowerTicket { step_tx });
                return CoalesceRole::Follower(step_rx);
            }
            let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
            queue
                .waiters
                .push_back(WaiterEntry::Coalesceable { wake: wake_tx });
            wake_rx
        };
        match pending_rx.await {
            Ok(TurnGrant::Lead) => return CoalesceRole::Leader(LeaderGuard::new(key)),
            Ok(TurnGrant::Join(step_rx)) => return CoalesceRole::Follower(step_rx),
            Err(_) => continue,
        }
    }
}

pub(super) async fn enter_exclusive(key: ProjectQueueKey) -> ExclusiveGuard {
    loop {
        let pending_rx = {
            let mut map = project_queues().lock().unwrap_or_else(|e| e.into_inner());
            let queue = map.entry(key.clone()).or_default();
            if !queue.active {
                queue.active = true;
                queue.accepting_followers = false;
                return ExclusiveGuard { key };
            }
            let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
            queue
                .waiters
                .push_back(WaiterEntry::Exclusive { wake: wake_tx });
            wake_rx
        };
        if pending_rx.await.is_ok() {
            return ExclusiveGuard { key };
        }
    }
}

/// Apply one transition synchronously against the shared batch working snapshot.
/// On error, leaves `working` untouched so sibling mutations in the same
/// coalesced batch proceed cleanly without cross-caller contamination.
pub(super) fn apply_one_transition<F, T>(
    user_id: i64,
    working: &StdMutex<DispatchSnapshot>,
    batch_effects: &StdMutex<Vec<TransitionEffects>>,
    transition: &mut F,
) -> Result<(T, TransitionEffects), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let mut snapshot_guard = working.lock().unwrap_or_else(|e| e.into_inner());
    let mut candidate = snapshot_guard.clone();
    let (outcome, mut effects) = transition(&mut candidate)?;
    runtime::bind_worker_attempts(&mut candidate, &effects, user_id)?;
    if let Some(signal) = &effects.coordinator_wake {
        let marker = wake_marker_key(signal);
        let already_delivered = candidate
            .head_state
            .get(WAKE_MARKER_KEY)
            .and_then(Value::as_str)
            .is_some_and(|last| last == marker)
            || candidate
                .head_state
                .get(DELIVERED_WAKES_KEY)
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter()
                        .any(|entry| entry.as_str() == Some(marker.as_str()))
                });
        if already_delivered {
            // The durable marker proves this exact wake was delivered by an
            // earlier successful commit or an earlier caller in this batch.
            effects.coordinator_wake = None;
        } else {
            let mut delivered: Vec<Value> = candidate
                .head_state
                .get(DELIVERED_WAKES_KEY)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            delivered.push(Value::String(marker.clone()));
            candidate
                .head_state
                .insert(DELIVERED_WAKES_KEY.to_owned(), Value::Array(delivered));
            candidate
                .head_state
                .insert(WAKE_MARKER_KEY.to_owned(), Value::String(marker));
        }
    }
    *snapshot_guard = candidate;
    if !effects.spawn_commands.is_empty()
        || !effects.abort_commands.is_empty()
        || effects.coordinator_wake.is_some()
    {
        batch_effects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(effects.clone());
    }
    Ok((outcome, effects))
}

pub(super) async fn commit_with_cas_inner<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    mut transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot, TransitionEffects), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let key = project_queue_key(routes, user_id, project_path);
    'outer: loop {
        // Explicit idempotency command_ids require their own single-caller receipt
        // and serialize cleanly without coalescing; all other mutations coalesce
        // across concurrent in-process callers into one atomic head commit.
        let mut guard = if command_id.is_some() {
            let exclusive = enter_exclusive(key.clone()).await;
            let mut g = LeaderGuard::new(key.clone());
            // Transfer turn ownership from ExclusiveGuard to LeaderGuard cleanly.
            std::mem::forget(exclusive);
            g.active = true;
            g
        } else {
            match enter_coalesceable(key.clone()).await {
                CoalesceRole::Leader(guard) => guard,
                CoalesceRole::Follower(mut step_rx) => {
                    let mut last_outcome: Option<(T, TransitionEffects)> = None;
                    while let Some(step) = step_rx.recv().await {
                        match step {
                            FollowerStep::Apply {
                                working,
                                batch_effects,
                                ack,
                            } => {
                                // Sending the acknowledgement can immediately wake a
                                // leader on another thread. Release both shared owners
                                // before sending, including on rejection or unwind.
                                let applied = {
                                    let snapshot = working;
                                    let effects = batch_effects;
                                    apply_one_transition(
                                        user_id,
                                        &snapshot,
                                        &effects,
                                        &mut transition,
                                    )
                                };
                                match applied {
                                    Ok(pair) => {
                                        last_outcome = Some(pair);
                                        let _ = ack.send(true);
                                    }
                                    Err(err) => {
                                        let _ = ack.send(false);
                                        return Err(err);
                                    }
                                }
                            }
                            FollowerStep::Committed(committed_snapshot) => {
                                let Some((outcome, effects)) = last_outcome else {
                                    return Err(DispatchError::Unavailable(
                                        "Coalesced follower committed without an applied transition"
                                            .into(),
                                    ));
                                };
                                return Ok((outcome, *committed_snapshot, effects));
                            }
                            FollowerStep::Failed(err) => return Err(err),
                            FollowerStep::RetryQueue => continue 'outer,
                        }
                    }
                    // Leader exited before completing the batch; re-enter cleanly.
                    continue 'outer;
                }
            }
        };

        let mut snapshot = match load_snapshot(routes, user_id, project_path).await {
            Ok(snap) => snap,
            Err(err) => {
                guard.close_admission();
                guard.broadcast_failed(&err);
                return Err(err);
            }
        };
        guard.close_admission();

        let mut attempt = 0usize;
        let mut stalled_conflicts = 0usize;
        loop {
            attempt += 1;
            let working = Arc::new(StdMutex::new(snapshot.clone()));
            let batch_effects = Arc::new(StdMutex::new(Vec::new()));

            let leader_result =
                apply_one_transition(user_id, &working, &batch_effects, &mut transition);

            let mut active_followers = Vec::with_capacity(guard.followers.len());
            for follower in guard.followers.drain(..) {
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                if follower
                    .step_tx
                    .send(FollowerStep::Apply {
                        working: Arc::clone(&working),
                        batch_effects: Arc::clone(&batch_effects),
                        ack: ack_tx,
                    })
                    .is_ok()
                {
                    if let Ok(true) = ack_rx.await {
                        active_followers.push(follower);
                    }
                }
            }
            guard.followers = active_followers;

            if guard.followers.is_empty() {
                if let Err(err) = leader_result {
                    return Err(err);
                }
            }

            let mut next = match Arc::try_unwrap(working) {
                Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()),
                Err(shared) => shared.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            };
            let collected_effects = match Arc::try_unwrap(batch_effects) {
                Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()),
                Err(shared) => {
                    std::mem::take(&mut *shared.lock().unwrap_or_else(|e| e.into_inner()))
                }
            };

            let build_changes = || -> Result<Vec<Value>, DispatchError> {
                let mut changes = collect_changes(
                    "task_nodes",
                    &snapshot.nodes,
                    &next.nodes,
                    &snapshot.node_versions,
                )?;
                changes.extend(collect_changes(
                    "decisions",
                    &snapshot.decisions,
                    &next.decisions,
                    &snapshot.decision_versions,
                )?);
                changes.extend(collect_changes(
                    "decision_memos",
                    &snapshot.memos,
                    &next.memos,
                    &snapshot.memo_versions,
                )?);
                changes.extend(collect_changes(
                    "scoped_directives",
                    &snapshot.directives,
                    &next.directives,
                    &snapshot.directive_versions,
                )?);
                Ok(changes)
            };

            let mut changes = match build_changes() {
                Ok(changes) => changes,
                Err(err) => {
                    guard.broadcast_failed(&err);
                    return Err(err);
                }
            };

            for eff in &collected_effects {
                if let Err(err) =
                    runtime::persist_effects(routes, user_id, project_path, &mut next, eff).await
                {
                    guard.broadcast_failed(&err);
                    return Err(err);
                }
            }
            runtime::refresh_liveness_index(&mut next);
            changes.extend(std::mem::take(&mut next.extra_changes));

            // No-op transitions (a sweep Tick with nothing to retire, a repeated
            // idempotent resolution) never publish a head revision: the durable
            // state is already exactly what the transition produced.
            if changes.is_empty()
                && !snapshot.head_value.is_null()
                && next.head_state == snapshot.head_state
            {
                guard.broadcast_committed(&next);
                drop(guard);
                let (outcome, effects) = leader_result?;
                return Ok((outcome, next, effects));
            }

            let mut payload = owner_payload(user_id, project_path);
            payload.insert(
                "expected_revision".to_owned(),
                Value::from(snapshot.head_revision),
            );
            payload.insert("head".to_owned(), json!(next.head_state));
            payload.insert("changes".to_owned(), Value::Array(changes));

            guard.commit_started = true;
            match routes
                .command(
                    "project.dispatch.commit",
                    payload,
                    command_id.clone().map(|id| format!("{id}:{attempt}")),
                )
                .await
            {
                Ok(_) => {
                    guard.broadcast_committed(&next);
                    drop(guard);
                    let (outcome, effects) = leader_result?;
                    return Ok((outcome, next, effects));
                }
                Err(error) if error.code == "database_conflict" => {
                    guard.commit_started = false;
                    let reloaded = match load_snapshot(routes, user_id, project_path).await {
                        Ok(snap) => snap,
                        Err(load_err) => {
                            guard.broadcast_failed(&load_err);
                            return Err(load_err);
                        }
                    };
                    if reloaded.head_revision > snapshot.head_revision {
                        // Another process genuinely advanced the head: reset
                        // stalled counter and re-apply cleanly without sleeping.
                        stalled_conflicts = 0;
                    } else {
                        stalled_conflicts += 1;
                        if stalled_conflicts >= MAX_HEAD_CAS_RETRIES {
                            let conflict = DispatchError::Conflict(format!(
                                "Head CAS did not converge after {MAX_HEAD_CAS_RETRIES} attempts: {}",
                                error.message
                            ));
                            guard.broadcast_failed(&conflict);
                            return Err(conflict);
                        }
                    }
                    snapshot = reloaded;
                }
                Err(error) => {
                    let storage_err = DispatchError::Storage(error);
                    guard.broadcast_failed(&storage_err);
                    return Err(storage_err);
                }
            }
        }
    }
}

/// Read → in-memory transition → single head-CAS commit, retried on a
/// concurrent head or document version change. Effects are returned to the
/// caller and must be applied only after this function succeeds.
pub async fn commit_dag_transition_with_cas<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    mut transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<T, DispatchError>,
{
    let (outcome, snapshot, _effects) = commit_with_cas_inner(
        routes,
        user_id,
        project_path,
        |snapshot| {
            let outcome = transition(snapshot)?;
            Ok((
                outcome,
                TransitionEffects {
                    spawn_commands: Vec::new(),
                    abort_commands: Vec::new(),
                    coordinator_wake: None,
                },
            ))
        },
        command_id,
    )
    .await?;
    Ok((outcome, snapshot))
}

/// The production transition: commit first, then execute the effects through
/// the composed port. A commit failure (including an exhausted CAS retry loop)
/// returns before any effect is touched.
pub async fn commit_dag_transition_with_effects<F, T>(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    port: Option<Arc<dyn DispatchEffectPort>>,
    transition: F,
    command_id: Option<String>,
) -> Result<(T, DispatchSnapshot, EffectReport), DispatchError>
where
    F: FnMut(&mut DispatchSnapshot) -> Result<(T, TransitionEffects), DispatchError>,
{
    let (outcome, snapshot, _) =
        commit_with_cas_inner(routes, user_id, project_path, transition, command_id).await?;
    let report = runtime::replay_effects(routes, port, user_id, project_path, &snapshot).await;
    Ok((outcome, snapshot, report))
}

/// Publish one compiled DAG revision: the append-only
/// `dag_revisions` record (`rev:{dag_revision:08}`) and the head's active
/// pointer move in the same head-CAS commit. The caller is the compile/reconcile
/// owner (the resident harness); the permutation of node documents is written by
/// the same caller through [`commit_dag_transition_with_cas`].
pub async fn publish_dag_revision(
    routes: &NativeRoutes,
    user_id: i64,
    project_path: &str,
    dag_revision: u64,
    node_ids: &[String],
    max_parallel_slots: usize,
    source_directive_id: Option<&str>,
    now_ms: i64,
) -> Result<Value, DispatchError> {
    let revision_id = format!("rev:{dag_revision:08}");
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
                    return Err(DispatchError::Conflict(format!(
                        "DAG revision CAS did not converge after {MAX_HEAD_CAS_RETRIES} attempts"
                    )));
                }
            }
        }
        let existing =
            read_document(routes, user_id, project_path, "dag_revisions", &revision_id).await?;
        let expected_version = existing.as_ref().map(|(version, _)| *version).unwrap_or(0);

        let mut next = snapshot.clone();
        next.set_dag_head_with_nodes(dag_revision, max_parallel_slots, node_ids.to_vec(), now_ms);
        let record = json!({
            "revision": dag_revision,
            "projectPath": project_path,
            "nodeIds": node_ids,
            "maxParallelSlots": max_parallel_slots,
            "sourceDirectiveId": source_directive_id,
            "compiledAtMs": now_ms,
        });
        // A revision is immutable once published: an identical republish is an
        // idempotent no-op, a different payload under the same number is a
        // caller bug, never an overwrite.
        if let Some((_, existing_value)) = &existing {
            let same_identity = [
                "revision",
                "projectPath",
                "nodeIds",
                "maxParallelSlots",
                "sourceDirectiveId",
            ]
            .iter()
            .all(|key| existing_value.get(*key) == record.get(*key));
            if same_identity {
                return Ok(json!({
                    "revision": dag_revision,
                    "revisionId": revision_id,
                    "projectPath": project_path,
                    "headRevision": snapshot.head_revision,
                    "replayed": true,
                }));
            }
            return Err(DispatchError::Conflict(format!(
                "DAG revision {dag_revision} is already published with different content"
            )));
        }
        let mut payload_changes = vec![doc_change(
            "dag_revisions",
            &revision_id,
            expected_version,
            record,
        )?];
        let mut payload = owner_payload(user_id, project_path);
        payload.insert(
            "expected_revision".to_owned(),
            Value::from(snapshot.head_revision),
        );
        payload.insert("head".to_owned(), json!(next.head_state));
        payload.insert(
            "changes".to_owned(),
            Value::Array(std::mem::take(&mut payload_changes)),
        );
        match routes
            .command("project.dispatch.commit", payload, None)
            .await
        {
            Ok(_) => {
                return Ok(json!({
                    "revision": dag_revision,
                    "revisionId": revision_id,
                    "projectPath": project_path,
                    "headRevision": snapshot.head_revision + 1,
                }));
            }
            Err(error) if error.code == "database_conflict" => {
                last_conflict_head_rev = Some(snapshot.head_revision);
                continue;
            }
            Err(error) => return Err(DispatchError::Storage(error)),
        }
    }
}
