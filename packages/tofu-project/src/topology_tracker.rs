#![forbid(unsafe_code)]
//! DAG node topology state machine, worker leases, watchdog recovery and the
//! topology-board projection.
//!
//! Responsibility: own the authoritative `DagTaskNode` state (including the
//! compile-time blocker reason), worker step-level lease renewal, stalled
//! worker reaping, saturation metrics and the wave-column board snapshot.
//!
//! Entry points: [`mark_worker_running`], [`record_worker_activity_heartbeat`],
//! [`record_worker_step_heartbeat`], [`sweep_stalled_workers`],
//! [`build_topology_board_snapshot`].
//!
//! Invariants: every `Blocked` state carries a typed [`BlockerReason`]; every
//! timestamp is an explicit `now_ms`; no implicit clock reads.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::write_lease_arbiter::WriteIsolationMode;

pub const DEFAULT_WORKER_LEASE_TTL_MS: i64 = 180_000; // 3 分钟工具步级脉搏租约
pub const ADMITTING_TIMEOUT_MS: i64 = 15_000; // 15 秒会话派生超时自愈
/// Bounded budget for a worker whose durable claim stays live but whose turn
/// makes **no forward progress**. A wedged provider stream (a read that never
/// returns) or an infinite tool loop keeps `HeartbeatGuard` renewing the
/// durable worker-job claim every heartbeat, so no lease ever expires and the
/// watchdog would never bite. 25 minutes is far beyond any legitimate single
/// tool-silent generation window, so a live claim cannot hide a dead turn.
pub const WORKER_NO_PROGRESS_BUDGET_MS: i64 = 1_500_000; // 25 分钟无可观测进展预算

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BlockerReason {
    WaitDeps {
        unmet_node_ids: Vec<String>,
    },
    WaitFailedUpstream {
        failed_node_ids: Vec<String>,
    },
    WaitWorkerSlotQuota {
        active_workers: usize,
        max_parallel_slots: usize,
    },
    WaitModelPoolCooldown {
        pool_name: String,
        retry_after_ms: i64,
    },
    WaitRedlineDecision {
        decision_id: String,
        expires_at_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskNodeState {
    Blocked {
        blocker: BlockerReason,
    },
    Admitting {
        admitted_at_ms: i64,
        isolation: WriteIsolationMode,
        spawn_idempotency_key: String,
    },
    Running {
        worker_conv_id: String,
        attempt_id: String,
        isolation: WriteIsolationMode,
        started_at_ms: i64,
        lease_expires_at_ms: i64,
        step_count: u32,
        last_tool_name: Option<String>,
        touched_files_count: u32,
        /// Last time the executor reported *forward progress* (a tool step, a
        /// touched file, or streamed assistant output). Unlike
        /// `lease_expires_at_ms` this is never renewed by a heartbeat alone, so
        /// it bounds a turn that is wedged while its claim stays healthy.
        #[serde(default)]
        last_progress_at_ms: i64,
        /// The forward-progress counters observed at `last_progress_at_ms`,
        /// summed into one monotone fingerprint. An unchanged fingerprint is
        /// what "no progress" means; `0` is "never observed".
        #[serde(default)]
        progress_units: u64,
    },
    Verifying {
        worker_conv_id: String,
        isolation: WriteIsolationMode,
        checkpoint_sha: Option<String>,
        started_verify_at_ms: i64,
    },
    Stalled {
        worker_conv_id: Option<String>,
        detected_at_ms: i64,
        recovery_attempt: u8,
    },
    Succeeded {
        worker_conv_id: String,
        landed_sha: Option<String>,
        completed_at_ms: i64,
        note: Option<String>,
    },
    Failed {
        error_code: String,
        error_summary: String,
        failed_at_ms: i64,
    },
    Cancelled {
        reason: String,
        cancelled_at_ms: i64,
    },
}

impl TaskNodeState {
    pub fn holds_worker_slot(&self) -> bool {
        matches!(
            self,
            Self::Admitting { .. } | Self::Running { .. } | Self::Verifying { .. }
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::Cancelled { .. }
        )
    }

    /// True when the node can never make further progress in this DAG revision:
    /// either it reached a terminal outcome, or an upstream failure/cancellation
    /// permanently poisoned its dependency chain (`WaitFailedUpstream`).
    pub fn is_settled_or_poisoned(&self) -> bool {
        self.is_terminal()
            || matches!(
                self,
                Self::Blocked {
                    blocker: BlockerReason::WaitFailedUpstream { .. }
                }
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DagTaskNode {
    pub node_id: String,
    pub dag_revision: u64,
    pub spec_fingerprint: String,
    pub source_directive_id: Option<String>,
    pub title: String,
    pub prompt_spec: String,
    pub depends_on: Vec<String>,
    pub unmet_deps_count: usize,
    pub wave_index: u32,
    pub critical_path_weight: u32,
    pub read_scopes: Vec<String>,
    pub write_scopes: Vec<String>,
    /// Optional frozen worker model (see `NodeInputSpec::model`).
    #[serde(default)]
    pub model: Option<String>,
    pub allow_repo_wide_write: bool,
    pub allow_barrier_dep: bool,
    pub acceptance_checks: Vec<String>,
    pub resolved_decision_notes: Vec<String>,
    pub max_retries: u8,
    pub retry_count: u8,
    pub state: TaskNodeState,
}

pub fn mark_worker_running(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    worker_conv_id: String,
    attempt_id: String,
    now_ms: i64,
) -> Result<(), String> {
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    let isolation = match &node.state {
        TaskNodeState::Admitting { isolation, .. } | TaskNodeState::Running { isolation, .. } => {
            isolation.clone()
        }
        other => {
            return Err(format!(
                "Cannot transition node '{node_id}' to Running from {other:?}"
            ));
        }
    };
    node.state = TaskNodeState::Running {
        worker_conv_id,
        attempt_id,
        isolation,
        started_at_ms: now_ms,
        lease_expires_at_ms: now_ms.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS),
        step_count: 0,
        last_tool_name: None,
        touched_files_count: 0,
        last_progress_at_ms: now_ms,
        progress_units: 0,
    };
    Ok(())
}

/// Renew a running worker's lease because the **executor itself** reported
/// progress: a streamed model step, the durable worker-job heartbeat, or a
/// probe of the live turn. This is deliberately not a tool step — an attempt
/// that thinks, generates, or writes a long report for minutes without calling
/// a tool is still working, so the lease follows executor liveness rather than
/// tool cadence. `step_count`, `last_tool_name` and `touched_files_count` are
/// left alone: nothing here claims a tool ran.
///
/// Without this, the only lease renewal was [`record_worker_step_heartbeat`],
/// so any tool-silent (but live) attempt lost its lease after
/// [`DEFAULT_WORKER_LEASE_TTL_MS`] and the watchdog aborted it mid-work.
pub fn record_worker_activity_heartbeat(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    now_ms: i64,
) -> Result<(), String> {
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    if let TaskNodeState::Running {
        lease_expires_at_ms,
        ..
    } = &mut node.state
    {
        *lease_expires_at_ms = now_ms.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS);
        Ok(())
    } else {
        Err(format!("Node '{node_id}' is not in Running state"))
    }
}

pub fn record_worker_step_heartbeat(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    tool_name: Option<String>,
    touched_files_delta: u32,
    now_ms: i64,
) -> Result<(), String> {
    // A tool step is executor progress too: renew the lease first, then add the
    // step bookkeeping on the same node.
    record_worker_activity_heartbeat(nodes, node_id, now_ms)?;
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    if let TaskNodeState::Running {
        step_count,
        last_tool_name,
        touched_files_count,
        last_progress_at_ms,
        ..
    } = &mut node.state
    {
        *step_count = step_count.saturating_add(1);
        if tool_name.is_some() {
            *last_tool_name = tool_name;
        }
        *touched_files_count = touched_files_count.saturating_add(touched_files_delta);
        // A real tool step is forward progress, not just liveness.
        *last_progress_at_ms = now_ms;
        Ok(())
    } else {
        Err(format!("Node '{node_id}' is not in Running state"))
    }
}

/// Renew a running worker's lease **and** record the executor's forward-progress
/// evidence (`assistant_units` is the execution owner's monotone output counter;
/// tool steps and touched files are already on the node). The lease follows
/// liveness, but [`last_progress_at_ms`](TaskNodeState::Running) only advances
/// when the fingerprint actually changes — that is what bounds a turn whose
/// durable claim is renewed by a healthy heartbeat thread while the turn itself
/// is wedged. Returns whether the fingerprint advanced on this observation.
pub fn record_worker_progress(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    assistant_units: u64,
    now_ms: i64,
) -> Result<bool, String> {
    record_worker_activity_heartbeat(nodes, node_id, now_ms)?;
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    let TaskNodeState::Running {
        step_count,
        touched_files_count,
        last_progress_at_ms,
        progress_units,
        ..
    } = &mut node.state
    else {
        return Err(format!("Node '{node_id}' is not in Running state"));
    };
    let observed = u64::from(*step_count)
        .saturating_add(u64::from(*touched_files_count))
        .saturating_add(assistant_units);
    if *last_progress_at_ms <= 0 {
        // A node written before the budget existed has no baseline: adopt the
        // observation now instead of retroactively declaring the turn frozen.
        *last_progress_at_ms = now_ms;
        *progress_units = observed;
        return Ok(false);
    }
    if observed != *progress_units {
        *progress_units = observed;
        *last_progress_at_ms = now_ms;
        return Ok(true);
    }
    Ok(false)
}

/// True when a running worker has produced no forward progress for longer than
/// [`WORKER_NO_PROGRESS_BUDGET_MS`]. This is checked independently of the
/// durable claim, so a live-but-wedged attempt is still recovered.
pub fn worker_exceeded_no_progress_budget(node: &DagTaskNode, now_ms: i64) -> bool {
    match &node.state {
        TaskNodeState::Running {
            last_progress_at_ms,
            ..
        } if *last_progress_at_ms > 0 => {
            now_ms.saturating_sub(*last_progress_at_ms) > WORKER_NO_PROGRESS_BUDGET_MS
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchdogRecoveryReport {
    pub requeued_node_ids: Vec<String>,
    pub permanently_failed_node_ids: Vec<String>,
    pub abort_conv_ids: Vec<String>,
    /// Nodes recovered because their turn stopped making forward progress while
    /// its durable claim was still live (`WORKER_NO_PROGRESS`).
    pub no_progress_node_ids: Vec<String>,
}

pub fn sweep_stalled_workers(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    now_ms: i64,
) -> WatchdogRecoveryReport {
    let mut report = WatchdogRecoveryReport {
        requeued_node_ids: Vec::new(),
        permanently_failed_node_ids: Vec::new(),
        abort_conv_ids: Vec::new(),
        no_progress_node_ids: Vec::new(),
    };

    for node in nodes.values_mut() {
        let timed_out = match &node.state {
            TaskNodeState::Admitting { admitted_at_ms, .. }
                if now_ms.saturating_sub(*admitted_at_ms) > ADMITTING_TIMEOUT_MS =>
            {
                Some((None, "WORKER_ADMIT_TIMEOUT", "Worker admission timed out"))
            }
            TaskNodeState::Running {
                worker_conv_id,
                lease_expires_at_ms,
                ..
            } if now_ms > *lease_expires_at_ms => Some((
                Some(worker_conv_id.clone()),
                "WORKER_LEASE_STALLED",
                "Worker heartbeat stalled",
            )),
            // A live durable claim is not progress. When a turn is wedged inside
            // a live executor (provider stream that never returns, infinite
            // tool loop) the heartbeat keeps the lease fresh forever, so the
            // watchdog needs a budget that no heartbeat can renew.
            TaskNodeState::Running {
                worker_conv_id,
                last_progress_at_ms,
                ..
            } if *last_progress_at_ms > 0
                && now_ms.saturating_sub(*last_progress_at_ms) > WORKER_NO_PROGRESS_BUDGET_MS =>
            {
                Some((
                    Some(worker_conv_id.clone()),
                    "WORKER_NO_PROGRESS",
                    "Worker made no forward progress",
                ))
            }
            TaskNodeState::Verifying {
                worker_conv_id,
                started_verify_at_ms,
                ..
            } if now_ms.saturating_sub(*started_verify_at_ms) > DEFAULT_WORKER_LEASE_TTL_MS => {
                Some((
                    Some(worker_conv_id.clone()),
                    "VERIFICATION_STALLED",
                    "Worker verification timed out",
                ))
            }
            _ => None,
        };

        let Some((maybe_conv, error_code, error_prefix)) = timed_out else {
            continue;
        };
        if let Some(ref cid) = maybe_conv {
            report.abort_conv_ids.push(cid.clone());
        }
        if error_code == "WORKER_NO_PROGRESS" {
            report.no_progress_node_ids.push(node.node_id.clone());
        }

        if node.retry_count < node.max_retries {
            node.retry_count += 1;
            node.state = TaskNodeState::Blocked {
                blocker: BlockerReason::WaitWorkerSlotQuota {
                    active_workers: 0,
                    max_parallel_slots: 0,
                },
            };
            report.requeued_node_ids.push(node.node_id.clone());
        } else {
            node.state = TaskNodeState::Failed {
                error_code: error_code.into(),
                error_summary: format!("{error_prefix} and exhausted {} retries", node.max_retries),
                failed_at_ms: now_ms,
            };
            report
                .permanently_failed_node_ids
                .push(node.node_id.clone());
        }
    }
    report
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaturationMetrics {
    pub running_or_verifying_count: usize,
    pub max_parallel_slots: usize,
    pub saturation_pct: u8,
    pub ready_waiting_quota_count: usize,
    pub waiting_deps_count: usize,
    pub waiting_redline_count: usize,
    pub isolated_worktrees_active: usize,
    pub succeeded_count: usize,
    pub failed_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveColumnProjection {
    pub wave_index: u32,
    pub nodes: Vec<DagTaskNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopologyBoardSnapshot {
    pub dag_revision: u64,
    pub saturation: SaturationMetrics,
    pub waves: Vec<WaveColumnProjection>,
}

pub fn build_topology_board_snapshot(
    dag_revision: u64,
    nodes: &BTreeMap<String, DagTaskNode>,
    max_parallel_slots: usize,
) -> TopologyBoardSnapshot {
    let mut running_or_verifying = 0usize;
    let mut waiting_quota = 0usize;
    let mut waiting_deps = 0usize;
    let mut waiting_redline = 0usize;
    let mut isolated_worktrees = 0usize;
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut by_wave: BTreeMap<u32, Vec<DagTaskNode>> = BTreeMap::new();

    for node in nodes.values() {
        by_wave
            .entry(node.wave_index)
            .or_default()
            .push(node.clone());

        match &node.state {
            TaskNodeState::Admitting { isolation, .. }
            | TaskNodeState::Running { isolation, .. }
            | TaskNodeState::Verifying { isolation, .. } => {
                running_or_verifying += 1;
                if matches!(isolation, WriteIsolationMode::IsolatedTaskWorktree { .. }) {
                    isolated_worktrees += 1;
                }
            }
            TaskNodeState::Blocked { blocker } => match blocker {
                BlockerReason::WaitWorkerSlotQuota { .. }
                | BlockerReason::WaitModelPoolCooldown { .. } => waiting_quota += 1,
                BlockerReason::WaitDeps { .. } | BlockerReason::WaitFailedUpstream { .. } => {
                    waiting_deps += 1;
                }
                BlockerReason::WaitRedlineDecision { .. } => waiting_redline += 1,
            },
            TaskNodeState::Succeeded { .. } => succeeded += 1,
            TaskNodeState::Failed { .. } => failed += 1,
            TaskNodeState::Stalled { .. } | TaskNodeState::Cancelled { .. } => {}
        }
    }

    let denom = max_parallel_slots.max(1);
    let pct = ((running_or_verifying.min(denom) * 100) / denom) as u8;

    let waves = by_wave
        .into_iter()
        .map(|(wave_index, mut wave_nodes)| {
            wave_nodes.sort_by(|a, b| {
                b.critical_path_weight
                    .cmp(&a.critical_path_weight)
                    .then_with(|| a.node_id.cmp(&b.node_id))
            });
            WaveColumnProjection {
                wave_index,
                nodes: wave_nodes,
            }
        })
        .collect();

    TopologyBoardSnapshot {
        dag_revision,
        saturation: SaturationMetrics {
            running_or_verifying_count: running_or_verifying,
            max_parallel_slots,
            saturation_pct: pct,
            ready_waiting_quota_count: waiting_quota,
            waiting_deps_count: waiting_deps,
            waiting_redline_count: waiting_redline,
            isolated_worktrees_active: isolated_worktrees,
            succeeded_count: succeeded,
            failed_count: failed,
        },
        waves,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write_lease_arbiter::WriteIsolationMode;

    fn admitting_node(node_id: &str) -> DagTaskNode {
        DagTaskNode {
            node_id: node_id.to_owned(),
            dag_revision: 1,
            spec_fingerprint: "fp".into(),
            source_directive_id: None,
            title: node_id.to_owned(),
            prompt_spec: "prompt".into(),
            depends_on: Vec::new(),
            unmet_deps_count: 0,
            wave_index: 0,
            critical_path_weight: 0,
            read_scopes: Vec::new(),
            write_scopes: vec!["src".into()],
            model: None,
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: Vec::new(),
            resolved_decision_notes: Vec::new(),
            max_retries: 1,
            retry_count: 0,
            state: TaskNodeState::Admitting {
                admitted_at_ms: 0,
                isolation: WriteIsolationMode::SharedCheckoutDisjoint,
                spawn_idempotency_key: "spw:0123456789abcdef".into(),
            },
        }
    }

    fn running_node(started_at_ms: i64) -> BTreeMap<String, DagTaskNode> {
        let mut nodes = BTreeMap::new();
        nodes.insert("n1".to_owned(), admitting_node("n1"));
        mark_worker_running(
            &mut nodes,
            "n1",
            "conv-worker".into(),
            "attempt-1".into(),
            started_at_ms,
        )
        .expect("admitted node starts");
        nodes
    }

    fn lease_expires_at(nodes: &BTreeMap<String, DagTaskNode>) -> i64 {
        match &nodes["n1"].state {
            TaskNodeState::Running {
                lease_expires_at_ms,
                ..
            } => *lease_expires_at_ms,
            other => panic!("expected running, got {other:?}"),
        }
    }

    /// A worker that calls no tool for five minutes but keeps reporting
    /// executor progress (streamed model step / durable job heartbeat) keeps its
    /// lease and is never reaped by the watchdog.
    #[test]
    fn executor_progress_keeps_a_tool_silent_worker_alive() {
        let started_at_ms = 1_000_000;
        let mut nodes = running_node(started_at_ms);
        // The very first renewal is what a tool step would have produced; from
        // here on nothing calls a tool for the whole five minutes.
        for minute in 1..=5 {
            let now_ms = started_at_ms + minute * 60_000;
            record_worker_activity_heartbeat(&mut nodes, "n1", now_ms)
                .expect("running worker renews");
        }
        assert_eq!(
            lease_expires_at(&nodes),
            started_at_ms + 300_000 + DEFAULT_WORKER_LEASE_TTL_MS
        );

        let report = sweep_stalled_workers(&mut nodes, started_at_ms + 300_000);
        assert!(
            report.abort_conv_ids.is_empty(),
            "a tool-silent but progressing attempt must not be aborted: {report:?}"
        );
        assert!(
            report.requeued_node_ids.is_empty() && report.permanently_failed_node_ids.is_empty()
        );
        assert!(matches!(
            nodes["n1"].state,
            TaskNodeState::Running { ref attempt_id, step_count, .. }
                if attempt_id == "attempt-1" && step_count == 0
        ));

        // The lease is still a real deadline: silence past the TTL is reaped.
        let report = sweep_stalled_workers(
            &mut nodes,
            started_at_ms + 300_000 + DEFAULT_WORKER_LEASE_TTL_MS + 1,
        );
        assert_eq!(report.abort_conv_ids, vec!["conv-worker".to_owned()]);
        assert_eq!(report.requeued_node_ids, vec!["n1".to_owned()]);
    }

    /// The watchdog must keep working: an attempt that reports no progress at
    /// all is still aborted exactly one TTL after its last sign of life.
    #[test]
    fn an_attempt_with_no_progress_is_still_aborted() {
        let started_at_ms = 1_000_000;
        let mut nodes = running_node(started_at_ms);

        let report = sweep_stalled_workers(&mut nodes, started_at_ms + DEFAULT_WORKER_LEASE_TTL_MS);
        assert!(
            report.abort_conv_ids.is_empty(),
            "the lease is still valid at exactly the deadline"
        );

        let report =
            sweep_stalled_workers(&mut nodes, started_at_ms + DEFAULT_WORKER_LEASE_TTL_MS + 1);
        assert_eq!(report.abort_conv_ids, vec!["conv-worker".to_owned()]);
        assert_eq!(report.requeued_node_ids, vec!["n1".to_owned()]);
        assert!(
            !matches!(nodes["n1"].state, TaskNodeState::Running { .. }),
            "the stalled attempt no longer owns the node: {:?}",
            nodes["n1"].state
        );
        assert_eq!(nodes["n1"].retry_count, 1);
    }

    /// An activity renewal is not a tool step: the board must not see a phantom
    /// tool or step counter just because the attempt is alive.
    #[test]
    fn activity_renewal_does_not_fake_tool_steps() {
        let mut nodes = running_node(1_000_000);
        record_worker_activity_heartbeat(&mut nodes, "n1", 1_060_000).expect("renewal");
        match &nodes["n1"].state {
            TaskNodeState::Running {
                step_count,
                last_tool_name,
                touched_files_count,
                ..
            } => {
                assert_eq!(*step_count, 0);
                assert_eq!(*last_tool_name, None);
                assert_eq!(*touched_files_count, 0);
            }
            other => panic!("expected running, got {other:?}"),
        }
        assert_eq!(
            lease_expires_at(&nodes),
            1_060_000 + DEFAULT_WORKER_LEASE_TTL_MS
        );

        // A real tool step still advances the step bookkeeping.
        record_worker_step_heartbeat(&mut nodes, "n1", Some("write_file".into()), 1, 1_065_000)
            .expect("step");
        match &nodes["n1"].state {
            TaskNodeState::Running {
                step_count,
                last_tool_name,
                touched_files_count,
                ..
            } => {
                assert_eq!(*step_count, 1);
                assert_eq!(last_tool_name.as_deref(), Some("write_file"));
                assert_eq!(*touched_files_count, 1);
            }
            other => panic!("expected running, got {other:?}"),
        }
    }

    #[test]
    fn activity_renewal_refuses_a_node_that_is_not_running() {
        let mut nodes = BTreeMap::new();
        nodes.insert("n1".to_owned(), admitting_node("n1"));
        let error = record_worker_activity_heartbeat(&mut nodes, "n1", 1_000)
            .expect_err("only a running worker holds a lease");
        assert!(error.contains("not in Running state"), "{error}");
        let missing_err = record_worker_activity_heartbeat(&mut nodes, "missing", 1_000)
            .expect_err("unknown node must be rejected");
        assert!(missing_err.contains("missing"), "{missing_err}");
    }

    /// The unbounded false negative: a turn wedged inside a live executor (a
    /// provider stream that never returns, an infinite tool loop) keeps its
    /// durable claim renewed by a healthy heartbeat thread, so no lease ever
    /// expires. The no-progress budget must still abort it inside thirty
    /// simulated minutes.
    #[test]
    fn a_live_claim_with_a_frozen_turn_is_aborted_by_the_no_progress_budget() {
        let started_at_ms = 1_000_000;
        let thirty_minutes = 1_800_000;
        let mut nodes = running_node(started_at_ms);
        let mut aborted_at_ms = None;
        let mut now_ms = started_at_ms;
        while now_ms < started_at_ms + thirty_minutes {
            now_ms += 20_000;
            // The heartbeat renews the claim; the turn produces nothing.
            record_worker_progress(&mut nodes, "n1", 0, now_ms).expect("a live claim renews");
            assert_eq!(
                lease_expires_at(&nodes),
                now_ms + DEFAULT_WORKER_LEASE_TTL_MS,
                "the durable claim stays healthy for the whole wedge"
            );
            let report = sweep_stalled_workers(&mut nodes, now_ms);
            if !report.abort_conv_ids.is_empty() {
                assert_eq!(report.no_progress_node_ids, vec!["n1".to_owned()]);
                aborted_at_ms = Some(now_ms);
                break;
            }
        }
        let aborted_at_ms = aborted_at_ms
            .expect("a claim that is renewed forever by a heartbeat must not hide a wedged turn");
        assert!(
            aborted_at_ms <= started_at_ms + WORKER_NO_PROGRESS_BUDGET_MS + 20_000,
            "the abort is bounded by the budget plus one heartbeat: {aborted_at_ms}"
        );
        assert!(
            matches!(nodes["n1"].state, TaskNodeState::Blocked { .. }),
            "the wedged attempt no longer owns the node: {:?}",
            nodes["n1"].state
        );
        assert_eq!(nodes["n1"].retry_count, 1);
    }

    /// The counterpart: an attempt that streams assistant output for thirty
    /// simulated minutes without ever calling a tool is still working, so the
    /// no-progress budget must never fire on it.
    #[test]
    fn a_tool_silent_worker_that_keeps_generating_outlives_the_budget() {
        let started_at_ms = 1_000_000;
        let mut nodes = running_node(started_at_ms);
        let mut assistant_units = 0u64;
        let mut now_ms = started_at_ms;
        // Forty simulated minutes: well past the no-progress budget.
        while now_ms < started_at_ms + 2_400_000 {
            now_ms += 20_000;
            assistant_units += 40;
            assert!(
                record_worker_progress(&mut nodes, "n1", assistant_units, now_ms)
                    .expect("a live claim renews"),
                "streamed output advances progress at {now_ms}"
            );
            let report = sweep_stalled_workers(&mut nodes, now_ms);
            assert!(
                report.abort_conv_ids.is_empty(),
                "a generating worker is never reaped at {now_ms}: {report:?}"
            );
        }
        assert!(matches!(
            nodes["n1"].state,
            TaskNodeState::Running {
                step_count: 0,
                touched_files_count: 0,
                ..
            }
        ));
        assert!(!worker_exceeded_no_progress_budget(
            &nodes["n1"],
            now_ms + WORKER_NO_PROGRESS_BUDGET_MS
        ));
    }

    /// The budget never fires on a node the executor never observed progress
    /// for: the first observation only establishes the baseline.
    #[test]
    fn a_first_observation_only_starts_the_no_progress_budget() {
        let mut nodes = running_node(21_000);
        {
            let TaskNodeState::Running {
                last_progress_at_ms,
                progress_units,
                ..
            } = &mut nodes.get_mut("n1").unwrap().state
            else {
                panic!("running");
            };
            // A node persisted before the budget existed.
            *last_progress_at_ms = 0;
            *progress_units = 0;
        }
        assert!(!worker_exceeded_no_progress_budget(&nodes["n1"], 9_999_999));
        assert!(!record_worker_progress(&mut nodes, "n1", 0, 9_999_999).expect("renews"));
        assert!(!worker_exceeded_no_progress_budget(
            &nodes["n1"],
            9_999_999 + WORKER_NO_PROGRESS_BUDGET_MS
        ));
        assert!(worker_exceeded_no_progress_budget(
            &nodes["n1"],
            9_999_999 + WORKER_NO_PROGRESS_BUDGET_MS + 1
        ));
        let mut other = nodes["n1"].clone();
        other.state = TaskNodeState::Succeeded {
            worker_conv_id: "conv-worker".into(),
            landed_sha: None,
            completed_at_ms: 1,
            note: None,
        };
        assert!(!worker_exceeded_no_progress_budget(&other, i64::MAX));
    }
}
