//! Post-commit DAG transition effect types and replay engine.

use super::*;

/// The execution owner's command surface for DAG transition effects. The host
/// never creates sessions itself; a composition that owns resident execution
/// attaches this port. Implementations must be idempotent on
/// `SpawnWorkerCommand::spawn_idempotency_key` because a lost HTTP response can
/// replay the same committed transition.
pub enum WorkerProbe {
    Unknown,
    Active,
    Stalled,
    Settled {
        success: bool,
        detail: String,
        checkpoint_sha: Option<String>,
    },
}

/// Outcome of one coordinator wake attempt, recorded as the `outcome` field of
/// the `coordinator.wake` lead-audit record (`docs/LOGGING.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorWakeOutcome {
    Dispatched,
    Steered,
    Queued,
    Noop,
}

impl CoordinatorWakeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dispatched => "dispatched",
            Self::Steered => "steered",
            Self::Queued => "queued",
            Self::Noop => "noop",
        }
    }
}

/// Record one coordinator wake attempt on the durable lead-audit stream
/// (`coordinator.wake`, `docs/LOGGING.md`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_coordinator_wake_attempt(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    target_conv: &str,
    wake_key: &str,
    outcome: &str,
    reason: &str,
    error: Option<&str>,
) {
    dispatch_events::record_coordinator_wake(
        &routes.logs_dir(),
        owner,
        project,
        target_conv,
        wake_key,
        outcome,
        reason,
        error,
    );
}

/// Forward-progress evidence beyond tool steps. A live attempt that thinks,
/// generates or streams output advances `assistant_units` without ever calling
/// a tool, which is what separates real work from a wedged turn that only
/// keeps its durable claim alive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerProgress {
    /// Monotone count of assistant output units the owner observed for this
    /// attempt (streamed segments / tokens). `0` means "no evidence".
    pub assistant_units: u64,
}

/// Verification request handed to the execution owner when a writable or
/// acceptance-checked node enters `Verifying`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyNodeCommand {
    pub dag_revision: u64,
    pub node_id: String,
    pub worker_conv_id: String,
    pub checkpoint_sha: Option<String>,
    pub write_scopes: Vec<String>,
    pub acceptance_checks: Vec<String>,
}

/// Deterministic verification outcome produced by `DispatchEffectPort::verify_node`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationOutcome {
    pub passed: bool,
    pub landed_sha: Option<String>,
    pub evidence: String,
}

pub trait DispatchEffectPort: Send + Sync + 'static {
    fn probe_worker(&self, _owner: i64, _conversation: &str) -> Result<WorkerProbe, String> {
        Ok(WorkerProbe::Unknown)
    }

    /// Forward-progress evidence the execution owner can prove beyond tool
    /// cadence. `None` (the default) means the owner has no such counter, and
    /// the sweeper falls back to the node's own step/file counters — the
    /// no-progress budget still bounds a wedged turn, it just cannot credit
    /// tool-silent generation.
    fn worker_progress(&self, _owner: i64, _conversation: &str) -> Option<WorkerProgress> {
        None
    }
    fn verify_node(
        &self,
        _owner: i64,
        _project: &str,
        _command: &VerifyNodeCommand,
    ) -> Result<Option<VerificationOutcome>, String> {
        Ok(None)
    }
    fn wake_coordinator(
        &self,
        _owner: i64,
        _project: &str,
        _conversation: &str,
        _key: &str,
        _brief: &str,
    ) -> Result<CoordinatorWakeOutcome, String> {
        Ok(CoordinatorWakeOutcome::Noop)
    }

    /// Notify the active execution owner (`tofu-engine serve` or embedded
    /// `NativeExecutionHost`) that a live steer was committed for `task_id`.
    fn notify_steer(
        &self,
        _owner: i64,
        _task_id: &str,
        _command_id: &str,
        _text: &str,
        _author: Option<&Value>,
    ) -> bool {
        false
    }

    /// Wake the resident execution host (`tofu-engine serve`) so newly
    /// dispatched worker jobs or queued conversation items on an idle lane
    /// start immediately without waiting for the next horizon tick.
    fn wake_resident(&self, _owner: i64) -> bool {
        false
    }

    fn abort_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &AbortWorkerCommand,
    ) -> Result<(), String>;
    fn spawn_worker(
        &self,
        owner_user_id: i64,
        project_path: &str,
        command: &SpawnWorkerCommand,
    ) -> Result<(), String>;
}

/// What the host actually executed after a commit won.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectReport {
    pub aborted: Vec<String>,
    pub spawned: Vec<String>,
    pub wake: Option<String>,
    pub wake_target: Option<String>,
    pub errors: Vec<String>,
    pub(crate) has_retryable_errors: bool,
    pub(crate) retired_wake_fault: Option<String>,
}

/// Classify permanent `coordinator_wake` configuration/lifecycle errors that
/// will never succeed on subsequent 15 s ticks so `replay_effects` retires them
/// and surfaces an explicit fault instead of retrying infinitely.
pub(crate) fn is_permanent_coordinator_wake_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("permanent:")
        || lower.contains("no selected model")
        || lower.contains("missing_model")
        || lower.contains("model is required")
        || lower.contains("no model configured")
        || lower.contains("archived")
        || lower.contains("does not admit new work")
        || lower.contains("conversation not found")
        || lower.contains("conversation_not_found")
        || lower.contains("database_not_found")
        || lower.contains("invalid owner")
        || lower.contains("workspace path is not available")
        || lower.contains("permission denied")
}

impl EffectReport {
    pub fn is_empty(&self) -> bool {
        self.aborted.is_empty()
            && self.spawned.is_empty()
            && self.wake.is_none()
            && self.errors.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "aborted": self.aborted,
            "spawned": self.spawned,
            "wake": self.wake,
            "wakeTarget": self.wake_target,
            "errors": self.errors,
        })
    }
}

/// Durable identity of one wake, used to deliver it at most once per DAG
/// revision even when the same transition is replayed after a lost response.
pub(super) fn wake_marker_key(signal: &CoordinatorWakeSignal) -> String {
    match signal {
        CoordinatorWakeSignal::DagAllTerminal { dag_revision, .. } => {
            format!("dag_all_terminal:r{dag_revision}")
        }
        CoordinatorWakeSignal::NodeExhaustedRetries {
            dag_revision,
            failed_node_id,
            ..
        } => format!("node_exhausted_retries:r{dag_revision}:{failed_node_id}"),
        CoordinatorWakeSignal::NodeAwaitingVerification {
            dag_revision,
            node_id,
            worker_conv_id,
            ..
        } => format!("node_awaiting_verification:r{dag_revision}:{node_id}:{worker_conv_id}"),
    }
}

pub(super) fn wake_reason(signal: &CoordinatorWakeSignal) -> String {
    match signal {
        CoordinatorWakeSignal::DagAllTerminal { .. } => "dag_all_terminal".to_owned(),
        CoordinatorWakeSignal::NodeExhaustedRetries { failed_node_id, .. } => {
            format!("node_exhausted_retries:{failed_node_id}")
        }
        CoordinatorWakeSignal::NodeAwaitingVerification { node_id, .. } => {
            format!("node_awaiting_verification:{node_id}")
        }
    }
}

/// Execute a committed transition's effects. The caller must invoke this only
/// after [`commit_with_cas_inner`] returned `Ok`; the function itself cannot
/// observe the commit, so the ordering lives in the one wrapper below.
///
/// Order is contractual: aborts free worker slots first, spawns fill them next,
/// and the coordinator wake is delivered last so the L1 sees the settled state.
pub async fn apply_transition_effects(
    routes: &NativeRoutes,
    port: Option<Arc<dyn DispatchEffectPort>>,
    user_id: i64,
    project_path: &str,
    effects: TransitionEffects,
) -> EffectReport {
    let TransitionEffects {
        spawn_commands,
        abort_commands,
        coordinator_wake,
    } = effects;
    let mut report = EffectReport::default();
    if !abort_commands.is_empty() || !spawn_commands.is_empty() {
        match port.clone() {
            Some(port) => {
                let owner = user_id;
                let project = project_path.to_owned();
                let abort_port = Arc::clone(&port);
                let abort_project = project.clone();
                let joined = crate::spawn_blocking(move || {
                    let mut report = EffectReport::default();
                    let mut aborted: BTreeSet<String> = BTreeSet::new();
                    for command in &abort_commands {
                        if !aborted.insert(command.worker_conv_id.clone()) {
                            continue;
                        }
                        match abort_port.abort_worker(owner, &abort_project, command) {
                            Ok(()) => report.aborted.push(command.worker_conv_id.clone()),
                            Err(error) => report
                                .errors
                                .push(format!("abort worker {}: {error}", command.node_id)),
                        }
                    }
                    report
                })
                .await;
                match joined {
                    Ok(applied) => {
                        if !applied.errors.is_empty() {
                            report.has_retryable_errors = true;
                        }
                        report.aborted = applied.aborted;
                        report.errors.extend(applied.errors);
                    }
                    Err(error) => {
                        report.has_retryable_errors = true;
                        report
                            .errors
                            .push(format!("dispatch effect worker task failed: {error}"));
                    }
                }
                let mut started = BTreeSet::new();
                let mut jobs = tokio::task::JoinSet::new();
                for command in spawn_commands {
                    if !started.insert(command.spawn_idempotency_key.clone()) {
                        continue;
                    }
                    if matches!(
                        command.isolation,
                        tofu_project::write_lease_arbiter::WriteIsolationMode::IsolatedTaskWorktree { .. }
                    ) && !command.write_scopes.is_empty()
                    {
                        routes.notify_project_path_overlap(
                            owner,
                            &project,
                            &command.write_scopes,
                            Some(&command.node_id),
                        );
                    }
                    let project = project.clone();
                    let port = Arc::clone(&port);
                    jobs.spawn_blocking(move || {
                        port.spawn_worker(owner, &project, &command)
                            .map(|_| command.spawn_idempotency_key)
                            .map_err(|error| format!("spawn worker {}: {error}", command.node_id))
                    });
                }
                while let Some(result) = jobs.join_next().await {
                    match result {
                        Ok(Ok(key)) => report.spawned.push(key),
                        Ok(Err(error)) => {
                            report.has_retryable_errors = true;
                            report.errors.push(error);
                        }
                        Err(error) => {
                            report.has_retryable_errors = true;
                            report
                                .errors
                                .push(format!("dispatch spawn task failed: {error}"));
                        }
                    }
                }
                report.spawned.sort();
            }
            None => {
                report.has_retryable_errors = true;
                for command in &abort_commands {
                    report.errors.push(format!(
                        "dispatch_effect_port_unavailable: cannot abort worker {} for node {}",
                        command.worker_conv_id, command.node_id
                    ));
                }
                for command in &spawn_commands {
                    report.errors.push(format!(
                        "dispatch_effect_port_unavailable: cannot spawn worker for node {} (key {})",
                        command.node_id, command.spawn_idempotency_key
                    ));
                }
            }
        }
    }

    if let Some(signal) = coordinator_wake {
        let reason = wake_reason(&signal);
        if let Ok((_, _, head_state)) = read_head(routes, user_id, project_path).await {
            if lifecycle_from_state(&head_state).ok().is_some_and(|lc| {
                lc.state == tofu_project::project_lifecycle::ProjectFollowUp::Archived
            }) {
                let has_open_work = load_snapshot(routes, user_id, project_path)
                    .await
                    .ok()
                    .is_some_and(|snapshot| {
                        snapshot
                            .active_nodes()
                            .into_values()
                            .any(|node| !node.state.is_terminal())
                            || !live_redline_decisions(&snapshot, now_millis()).is_empty()
                    });
                if !has_open_work {
                    let fault =
                        format!("coordinator wake (retired): project '{project_path}' is archived");
                    eprintln!("tofu-front-host: {fault}");
                    report.retired_wake_fault = Some(fault.clone());
                    report.errors.push(fault);
                    return report;
                }
            }
        }
        match crate::routes::projects::coordinator_conversation_id(routes, user_id, project_path)
            .await
        {
            Some(conversation_id) => {
                // The execution owner uses the intent identity for the Turn.
                // Push and SSE tell the browser about the accepted Turn.
                let key = format!(
                    "dag-wake:{}",
                    sha256_hex(
                        format!("{user_id}\0{project_path}\0{}", wake_marker_key(&signal))
                            .as_bytes(),
                    )
                );
                let brief = format!(
                    "Project dispatch recorded {reason}. Read the committed topology board and act on its evidence."
                );
                let Some(port) = port else {
                    report.has_retryable_errors = true;
                    report
                        .errors
                        .push("dispatch_effect_port_unavailable: coordinator wake".into());
                    record_coordinator_wake_attempt(
                        routes,
                        user_id,
                        project_path,
                        &conversation_id,
                        &key,
                        "error",
                        &reason,
                        Some("dispatch_effect_port_unavailable"),
                    );
                    return report;
                };
                let target = conversation_id.clone();
                let project = project_path.to_owned();
                let key_for_log = key.clone();
                match crate::spawn_blocking(move || {
                    port.wake_coordinator(user_id, &project, &target, &key, &brief)
                })
                .await
                {
                    Ok(Ok(outcome)) => {
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            outcome.as_str(),
                            &reason,
                            None,
                        );
                        routes.notify_conv_changed(user_id, &conversation_id, None, false);
                        report.wake = Some(reason);
                        report.wake_target = Some(conversation_id);
                    }
                    Ok(Err(error)) => {
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            "error",
                            &reason,
                            Some(&error),
                        );
                        if is_permanent_coordinator_wake_error(&error) {
                            let fault = format!("coordinator wake (retired): {error}");
                            eprintln!(
                                "tofu-front-host: retiring permanently invalid coordinator_wake for {project_path} ({conversation_id}): {error}"
                            );
                            report.retired_wake_fault = Some(fault.clone());
                            report.errors.push(fault);
                        } else {
                            report.has_retryable_errors = true;
                            report.errors.push(format!("coordinator wake: {error}"));
                        }
                    }
                    Err(error) => {
                        let message = format!("coordinator wake task: {error}");
                        record_coordinator_wake_attempt(
                            routes,
                            user_id,
                            project_path,
                            &conversation_id,
                            &key_for_log,
                            "error",
                            &reason,
                            Some(&message),
                        );
                        report.has_retryable_errors = true;
                        report.errors.push(message);
                    }
                }
            }
            None => {
                // An unbound project has no L1 conversation to wake; the durable
                // terminal state stays readable from the topology board.
                report.wake = Some(reason);
            }
        }
    }
    report
}
