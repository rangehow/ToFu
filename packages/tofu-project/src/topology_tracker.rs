#![forbid(unsafe_code)]
//! DAG node topology state machine, worker leases, watchdog recovery and the
//! topology-board projection.
//!
//! Responsibility: own the authoritative `DagTaskNode` state (including the
//! compile-time blocker reason), worker step-level lease renewal, stalled
//! worker reaping, saturation metrics and the wave-column board snapshot.
//!
//! Entry points: [`mark_worker_running`], [`record_worker_step_heartbeat`],
//! [`sweep_stalled_workers`], [`build_topology_board_snapshot`].
//!
//! Invariants: every `Blocked` state carries a typed [`BlockerReason`]; every
//! timestamp is an explicit `now_ms`; no implicit clock reads.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::write_lease_arbiter::WriteIsolationMode;

pub const DEFAULT_WORKER_LEASE_TTL_MS: i64 = 180_000; // 3 分钟工具步级脉搏租约
pub const ADMITTING_TIMEOUT_MS: i64 = 15_000; // 15 秒会话派生超时自愈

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
    };
    Ok(())
}

pub fn record_worker_step_heartbeat(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    tool_name: Option<String>,
    touched_files_delta: u32,
    now_ms: i64,
) -> Result<(), String> {
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    if let TaskNodeState::Running {
        lease_expires_at_ms,
        step_count,
        last_tool_name,
        touched_files_count,
        ..
    } = &mut node.state
    {
        *lease_expires_at_ms = now_ms.saturating_add(DEFAULT_WORKER_LEASE_TTL_MS);
        *step_count = step_count.saturating_add(1);
        if tool_name.is_some() {
            *last_tool_name = tool_name;
        }
        *touched_files_count = touched_files_count.saturating_add(touched_files_delta);
        Ok(())
    } else {
        Err(format!("Node '{node_id}' is not in Running state"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchdogRecoveryReport {
    pub requeued_node_ids: Vec<String>,
    pub permanently_failed_node_ids: Vec<String>,
    pub abort_conv_ids: Vec<String>,
}

pub fn sweep_stalled_workers(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    now_ms: i64,
) -> WatchdogRecoveryReport {
    let mut report = WatchdogRecoveryReport {
        requeued_node_ids: Vec::new(),
        permanently_failed_node_ids: Vec::new(),
        abort_conv_ids: Vec::new(),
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
                error_summary: format!(
                    "{error_prefix} and exhausted {} retries",
                    node.max_retries
                ),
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
