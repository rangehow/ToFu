#![forbid(unsafe_code)]
//! Static data-flow DAG compiler, zero-LLM saturation pump, settlement,
//! failure propagation, redline parking/yielding and whole-graph convergence.
//!
//! Responsibility: compile a validated task DAG, reconcile a revision without
//! disturbing preserved work, start every ready node up to the offered
//! parallel slots in one synchronous pass, settle/retry/fail nodes, park a
//! node for an `L3` redline (freeing its slot immediately), apply the owner or
//! timeout resolution, and decide the single clean `L1` wake point.
//!
//! Entry points: [`compile_dag_plan`], [`reconcile_dag_revision`],
//! [`pump_ready_frontier`], [`on_worker_verified_success`],
//! [`on_worker_verification_failed`], [`park_node_for_redline`],
//! [`apply_redline_resolution_to_dag`], [`cancel_directive_subtree`],
//! [`evaluate_coordinator_wake_if_settled`].
//!
//! Invariants: no clock reads (explicit `now_ms`), no async runtime, no
//! `HashMap` in state or fingerprints, and every dependency edge must carry
//! real read/write data flow unless marked as a barrier.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::topology_tracker::{BlockerReason, DagTaskNode, TaskNodeState};
use crate::write_lease_arbiter::{
    normalize_scope_prefix, scope_sets_intersect, ActiveWriteScopes, WriteIsolationMode,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeInputSpec {
    pub node_id: String,
    pub title: String,
    pub prompt_spec: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub read_scopes: Vec<String>,
    #[serde(default)]
    pub write_scopes: Vec<String>,
    #[serde(default)]
    pub allow_repo_wide_write: bool,
    #[serde(default)]
    pub allow_barrier_dep: bool,
    #[serde(default)]
    pub acceptance_checks: Vec<String>,
    /// Optional explicit worker model for this node. The execution owner welds
    /// it into the spawned L2 session; absent, the composition's worker policy
    /// decides, and a composition with no policy reports a typed effect error.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_max_retries")]
    pub max_retries: u8,
}

const fn default_max_retries() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnWorkerCommand {
    pub spawn_idempotency_key: String,
    pub node_id: String,
    pub dag_revision: u64,
    pub wave_index: u32,
    pub isolation: WriteIsolationMode,
    pub frozen_task_prompt: String,
    pub read_scopes: Vec<String>,
    pub write_scopes: Vec<String>,
    pub acceptance_checks: Vec<String>,
    /// Frozen worker model, copied from the node spec at warning time.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbortWorkerCommand {
    pub node_id: String,
    pub worker_conv_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "wake_reason", rename_all = "snake_case")]
pub enum CoordinatorWakeSignal {
    DagAllTerminal {
        dag_revision: u64,
        succeeded_count: usize,
        failed_count: usize,
        cancelled_count: usize,
    },
    NodeExhaustedRetries {
        dag_revision: u64,
        failed_node_id: String,
        error_summary: String,
    },
    NodeAwaitingVerification {
        dag_revision: u64,
        node_id: String,
        worker_conv_id: String,
        #[serde(default)]
        checkpoint_sha: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionEffects {
    pub spawn_commands: Vec<SpawnWorkerCommand>,
    pub abort_commands: Vec<AbortWorkerCommand>,
    pub coordinator_wake: Option<CoordinatorWakeSignal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum RedlineNodeResolution {
    ProceedWithOption { chosen_label: String },
    SkipAsSafeNoop { fallback_note: String },
    CancelHighRiskBranch { reason: String },
}

use tofu_bytes_util::sha256_hex_str as sha256_hex;

pub fn compute_spec_fingerprint(spec: &NodeInputSpec) -> String {
    let payload = format!(
        "p={}|d={:?}|r={:?}|w={:?}|c={:?}|wide={}|m={:?}",
        spec.prompt_spec.trim(),
        spec.depends_on,
        spec.read_scopes,
        spec.write_scopes,
        spec.acceptance_checks,
        spec.allow_repo_wide_write,
        spec.model
    );
    sha256_hex(&payload)[..32].to_owned()
}

/// Context fingerprint a redline proposal binds to. It is derived only from
/// durable DAG facts — the revision and every node's spec fingerprint — so the
/// host projection, the harness RPC and a coordinator all compute the same
/// value without sharing a secret or a clock.
pub fn compute_project_context_sha256(
    dag_revision: u64,
    nodes: &BTreeMap<String, DagTaskNode>,
) -> String {
    let mut parts: Vec<String> = nodes
        .values()
        .map(|node| format!("{}:{}", node.node_id, node.spec_fingerprint))
        .collect();
    parts.sort();
    sha256_hex(&format!("r{dag_revision}|{}", parts.join(",")))
}

pub fn compute_spawn_idempotency_key(
    project_path: &str,
    dag_revision: u64,
    node_id: &str,
    retry_count: u8,
) -> String {
    let digest = sha256_hex(&format!(
        "{project_path}:r{dag_revision}:{node_id}:try{retry_count}"
    ));
    format!("spw:{}", &digest[..32])
}

/// 静态编译并校验整张 DAG：
/// 对于任意依赖边 `parent -> child`（除非 `child.allow_barrier_dep == true` 或 `parent.write_scopes.is_empty()`），
/// 强制验证数据流交集公式：$(R_{\text{child}} \cup W_{\text{child}}) \cap W_{\text{parent}} \neq \emptyset$。
pub fn compile_dag_plan(
    dag_revision: u64,
    source_directive_id: Option<String>,
    raw_specs: Vec<NodeInputSpec>,
) -> Result<BTreeMap<String, DagTaskNode>, String> {
    if raw_specs.is_empty() {
        return Err("DAG must contain at least 1 node, got 0".to_owned());
    }

    let mut specs_by_id: BTreeMap<String, NodeInputSpec> = BTreeMap::new();
    for mut spec in raw_specs {
        let id = spec.node_id.trim().to_owned();
        if id.is_empty() {
            return Err("node_id cannot be empty".into());
        }
        spec.node_id = id.clone();

        let norm_reads: Vec<String> = spec
            .read_scopes
            .iter()
            .map(|s| normalize_scope_prefix(s))
            .collect::<Result<Vec<_>, _>>()?;
        let norm_writes: Vec<String> = spec
            .write_scopes
            .iter()
            .map(|s| normalize_scope_prefix(s))
            .collect::<Result<Vec<_>, _>>()?;

        if norm_writes.iter().any(|s| s.is_empty()) && !spec.allow_repo_wide_write {
            return Err(format!(
                "Node '{id}' requested root-wide write_scopes ('.' or '*') without allow_repo_wide_write=true; \
                 declare exact directory/file prefixes so sibling tasks can run in parallel"
            ));
        }

        spec.read_scopes = norm_reads;
        spec.write_scopes = norm_writes;

        let uniq_deps: BTreeSet<String> = spec
            .depends_on
            .into_iter()
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty())
            .collect();
        if uniq_deps.contains(&id) {
            return Err(format!("Self-dependency on node '{id}'"));
        }
        spec.depends_on = uniq_deps.into_iter().collect();

        if specs_by_id.insert(id.clone(), spec).is_some() {
            return Err(format!("Duplicate node_id '{id}' in DAG"));
        }
    }

    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut children_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (id, spec) in &specs_by_id {
        in_degree.insert(id.clone(), spec.depends_on.len());
        children_map.entry(id.clone()).or_default();
        for parent_id in &spec.depends_on {
            let parent = specs_by_id
                .get(parent_id)
                .ok_or_else(|| format!("Node '{id}' depends on unknown node '{parent_id}'"))?;

            if !spec.allow_barrier_dep && !parent.write_scopes.is_empty() {
                let mut child_combined = spec.read_scopes.clone();
                child_combined.extend(spec.write_scopes.iter().cloned());
                if !scope_sets_intersect(&child_combined, &parent.write_scopes) {
                    return Err(format!(
                        "Spurious serial edge '{parent_id}' -> '{id}' rejected: '{id}' neither reads nor writes \
                         any path in '{parent_id}'.write_scopes ({:?}). Remove this dependency so '{id}' runs in parallel!",
                        parent.write_scopes
                    ));
                }
            }
            children_map
                .entry(parent_id.clone())
                .or_default()
                .push(id.clone());
        }
    }

    let mut queue: VecDeque<String> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut wave_map: BTreeMap<String, u32> = BTreeMap::new();
    let mut topo_order: Vec<String> = Vec::with_capacity(specs_by_id.len());

    while let Some(u) = queue.pop_front() {
        let u_wave = wave_map.get(&u).copied().unwrap_or(0);
        topo_order.push(u.clone());
        if let Some(children) = children_map.get(&u) {
            for v in children {
                let candidate_wave = u_wave.saturating_add(1);
                let v_wave = wave_map.entry(v.clone()).or_insert(0);
                if candidate_wave > *v_wave {
                    *v_wave = candidate_wave;
                }
                if let Some(deg) = in_degree.get_mut(v) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(v.clone());
                    }
                }
            }
        }
    }

    if topo_order.len() != specs_by_id.len() {
        return Err("Cycle detected in DAG dependencies".into());
    }

    let mut weight_map: BTreeMap<String, u32> = BTreeMap::new();
    for u in topo_order.iter().rev() {
        let weight = children_map
            .get(u)
            .map(|ch| {
                ch.iter()
                    .map(|c| 1u32.saturating_add(weight_map.get(c).copied().unwrap_or(0)))
                    .fold(0u32, u32::saturating_add)
            })
            .unwrap_or(0);
        weight_map.insert(u.clone(), weight);
    }

    let mut compiled = BTreeMap::new();
    for (id, spec) in specs_by_id {
        let fp = compute_spec_fingerprint(&spec);
        let unmet = spec.depends_on.clone();
        let unmet_len = unmet.len();
        let blocker = if unmet_len == 0 {
            BlockerReason::WaitWorkerSlotQuota {
                active_workers: 0,
                max_parallel_slots: 0,
            }
        } else {
            BlockerReason::WaitDeps {
                unmet_node_ids: unmet,
            }
        };
        compiled.insert(
            id.clone(),
            DagTaskNode {
                node_id: id.clone(),
                dag_revision,
                spec_fingerprint: fp,
                source_directive_id: source_directive_id.clone(),
                title: spec.title,
                prompt_spec: spec.prompt_spec,
                depends_on: spec.depends_on,
                unmet_deps_count: unmet_len,
                wave_index: wave_map.get(&id).copied().unwrap_or(0),
                critical_path_weight: weight_map.get(&id).copied().unwrap_or(0),
                read_scopes: spec.read_scopes,
                write_scopes: spec.write_scopes,
                model: spec.model,
                allow_repo_wide_write: spec.allow_repo_wide_write,
                allow_barrier_dep: spec.allow_barrier_dep,
                acceptance_checks: spec.acceptance_checks,
                resolved_decision_notes: Vec::new(),
                max_retries: spec.max_retries,
                retry_count: 0,
                state: TaskNodeState::Blocked { blocker },
            },
        );
    }
    Ok(compiled)
}

pub fn evaluate_coordinator_wake_if_settled(
    dag_revision: u64,
    nodes: &BTreeMap<String, DagTaskNode>,
) -> Option<CoordinatorWakeSignal> {
    if nodes.is_empty() || !nodes.values().all(|n| n.state.is_settled_or_poisoned()) {
        return None;
    }
    let mut succeeded_count = 0usize;
    let mut failed_count = 0usize;
    let mut cancelled_count = 0usize;
    for node in nodes.values() {
        match node.state {
            TaskNodeState::Succeeded { .. } => succeeded_count += 1,
            TaskNodeState::Failed { .. } => failed_count += 1,
            TaskNodeState::Cancelled { .. }
            | TaskNodeState::Blocked {
                blocker: BlockerReason::WaitFailedUpstream { .. },
            } => cancelled_count += 1,
            _ => {}
        }
    }
    Some(CoordinatorWakeSignal::DagAllTerminal {
        dag_revision,
        succeeded_count,
        failed_count,
        cancelled_count,
    })
}

pub fn refresh_dependency_blockers(nodes: &mut BTreeMap<String, DagTaskNode>) {
    let succeeded_ids: BTreeSet<String> = nodes
        .values()
        .filter(|n| matches!(n.state, TaskNodeState::Succeeded { .. }))
        .map(|n| n.node_id.clone())
        .collect();

    let mut poisoned_ids: BTreeSet<String> = nodes
        .values()
        .filter(|n| {
            matches!(
                n.state,
                TaskNodeState::Failed { .. } | TaskNodeState::Cancelled { .. }
            )
        })
        .map(|n| n.node_id.clone())
        .collect();

    if !poisoned_ids.is_empty() {
        // Follow outgoing edges once even if node IDs sort in reverse
        // dependency order. The usual all-healthy pass needs no reverse map.
        let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for n in nodes.values() {
            for dep in &n.depends_on {
                children.entry(dep).or_default().push(&n.node_id);
            }
        }
        let mut queue: VecDeque<_> = poisoned_ids.iter().cloned().collect();
        while let Some(parent) = queue.pop_front() {
            for child in children.remove(parent.as_str()).into_iter().flatten() {
                if poisoned_ids.insert(child.to_owned()) {
                    queue.push_back(child.to_owned());
                }
            }
        }
    }

    for node in nodes.values_mut() {
        if node.state.is_terminal() || node.state.holds_worker_slot() {
            continue;
        }
        if matches!(
            node.state,
            TaskNodeState::Blocked {
                blocker: BlockerReason::WaitRedlineDecision { .. }
            }
        ) {
            continue;
        }

        let failed_upstreams: Vec<String> = node
            .depends_on
            .iter()
            .filter(|d| poisoned_ids.contains(*d))
            .cloned()
            .collect();
        if !failed_upstreams.is_empty() {
            node.unmet_deps_count = failed_upstreams.len();
            node.state = TaskNodeState::Blocked {
                blocker: BlockerReason::WaitFailedUpstream {
                    failed_node_ids: failed_upstreams,
                },
            };
            continue;
        }

        let unmet: Vec<String> = node
            .depends_on
            .iter()
            .filter(|d| !succeeded_ids.contains(*d))
            .cloned()
            .collect();
        node.unmet_deps_count = unmet.len();
        if !unmet.is_empty() {
            node.state = TaskNodeState::Blocked {
                blocker: BlockerReason::WaitDeps {
                    unmet_node_ids: unmet,
                },
            };
        }
    }
}

pub fn pump_ready_frontier(
    project_path: &str,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Vec<SpawnWorkerCommand> {
    let mut active_slots = 0usize;
    let mut active_writers = ActiveWriteScopes::default();
    let mut ready = Vec::new();

    for node in nodes.values_mut() {
        if node.state.holds_worker_slot() {
            active_slots += 1;
            active_writers.extend(&node.write_scopes);
        } else if node.unmet_deps_count == 0
            && matches!(
                &node.state,
                TaskNodeState::Blocked { blocker }
                    if !matches!(
                        blocker,
                        BlockerReason::WaitRedlineDecision { .. }
                            | BlockerReason::WaitFailedUpstream { .. }
                    )
            )
        {
            ready.push(node);
        }
    }

    ready.sort_unstable_by(|na, nb| {
        na.wave_index
            .cmp(&nb.wave_index)
            .then_with(|| nb.critical_path_weight.cmp(&na.critical_path_weight))
            .then_with(|| na.node_id.cmp(&nb.node_id))
    });

    let mut commands = Vec::with_capacity(
        ready
            .len()
            .min(max_parallel_slots.saturating_sub(active_slots)),
    );
    for node in ready {
        if active_slots >= max_parallel_slots {
            node.state = TaskNodeState::Blocked {
                blocker: BlockerReason::WaitWorkerSlotQuota {
                    active_workers: active_slots,
                    max_parallel_slots,
                },
            };
            continue;
        }

        let isolation = active_writers.admit(node.dag_revision, &node.node_id, &node.write_scopes);
        let idem_key = compute_spawn_idempotency_key(
            project_path,
            node.dag_revision,
            &node.node_id,
            node.retry_count,
        );
        let frozen_prompt = if node.resolved_decision_notes.is_empty() {
            node.prompt_spec.clone()
        } else {
            format!(
                "{}\n\n[RESOLVED_GOVERNANCE_DECISIONS]\n{}",
                node.prompt_spec,
                node.resolved_decision_notes.join("\n")
            )
        };

        node.state = TaskNodeState::Admitting {
            admitted_at_ms: now_ms,
            isolation: isolation.clone(),
            spawn_idempotency_key: idem_key.clone(),
        };
        active_slots += 1;

        commands.push(SpawnWorkerCommand {
            spawn_idempotency_key: idem_key,
            node_id: node.node_id.clone(),
            dag_revision: node.dag_revision,
            wave_index: node.wave_index,
            isolation,
            frozen_task_prompt: frozen_prompt,
            read_scopes: node.read_scopes.clone(),
            write_scopes: node.write_scopes.clone(),
            acceptance_checks: node.acceptance_checks.clone(),
            model: node.model.clone(),
        });
    }
    commands
}

pub fn reconcile_dag_revision(
    project_path: &str,
    prev_nodes: &BTreeMap<String, DagTaskNode>,
    next_dag_revision: u64,
    source_directive_id: Option<String>,
    next_specs: Vec<NodeInputSpec>,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Result<(BTreeMap<String, DagTaskNode>, TransitionEffects), String> {
    let mut next_nodes = compile_dag_plan(next_dag_revision, source_directive_id, next_specs)?;
    let mut abort_commands = Vec::new();

    let mut order: Vec<String> = next_nodes.keys().cloned().collect();
    order.sort_by_key(|id| next_nodes[id].wave_index);

    let mut preserved_succeeded: BTreeSet<String> = BTreeSet::new();

    for id in &order {
        let Some(prev) = prev_nodes.get(id) else {
            continue;
        };
        let Some(next) = next_nodes.get_mut(id) else {
            continue;
        };
        let same_fp = prev.spec_fingerprint == next.spec_fingerprint;
        let deps_all_preserved = next
            .depends_on
            .iter()
            .all(|dep| preserved_succeeded.contains(dep));

        if same_fp && deps_all_preserved {
            match &prev.state {
                TaskNodeState::Succeeded { .. } => {
                    next.state = prev.state.clone();
                    next.unmet_deps_count = 0;
                    preserved_succeeded.insert(id.clone());
                }
                TaskNodeState::Running { .. }
                | TaskNodeState::Verifying { .. }
                | TaskNodeState::Admitting { .. } => {
                    next.state = prev.state.clone();
                    next.retry_count = prev.retry_count;
                    next.unmet_deps_count = 0;
                }
                _ => {}
            }
        }
    }

    for (old_id, old_node) in prev_nodes {
        let preserved_running = next_nodes
            .get(old_id)
            .map(|n| n.state.holds_worker_slot() && n.spec_fingerprint == old_node.spec_fingerprint)
            .unwrap_or(false);
        if !preserved_running {
            if let TaskNodeState::Running { worker_conv_id, .. }
            | TaskNodeState::Verifying { worker_conv_id, .. } = &old_node.state
            {
                abort_commands.push(AbortWorkerCommand {
                    node_id: old_id.clone(),
                    worker_conv_id: worker_conv_id.clone(),
                    reason: format!("Preempted by DAG revision r{next_dag_revision}"),
                });
            }
        }
    }

    refresh_dependency_blockers(&mut next_nodes);
    let spawn_commands =
        pump_ready_frontier(project_path, &mut next_nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(next_dag_revision, &next_nodes);

    Ok((
        next_nodes,
        TransitionEffects {
            spawn_commands,
            abort_commands,
            coordinator_wake,
        },
    ))
}

pub fn on_worker_code_complete(
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    checkpoint_sha: Option<String>,
    now_ms: i64,
) -> Result<(), String> {
    let node = nodes
        .get_mut(node_id)
        .ok_or_else(|| format!("Node '{node_id}' not found"))?;
    match &node.state {
        TaskNodeState::Running {
            worker_conv_id,
            isolation,
            ..
        } => {
            node.state = TaskNodeState::Verifying {
                worker_conv_id: worker_conv_id.clone(),
                isolation: isolation.clone(),
                checkpoint_sha,
                started_verify_at_ms: now_ms,
            };
            Ok(())
        }
        other => Err(format!(
            "Node '{node_id}' cannot enter Verifying from {other:?}"
        )),
    }
}

/// Why a worker report must not move this node, if it must not.
///
/// The effect layer delivers at least once, so the same verdict can arrive
/// twice or out of order — after the node settled, or after an owner gate
/// closed it. A stale report must leave the authoritative state untouched
/// instead of revising it: otherwise settled work is landed twice, a
/// cancelled branch is resurrected, and an item retracted by the owner still
/// reports success. Callers see a typed refusal, never a silent rewrite.
fn stale_worker_report_refusal(node_id: &str, state: &TaskNodeState) -> Option<String> {
    match state {
        TaskNodeState::Succeeded { .. }
        | TaskNodeState::Failed { .. }
        | TaskNodeState::Cancelled { .. } => Some(format!(
            "Node '{node_id}' is already settled ({state:?}); \
             a re-delivered worker report cannot revise it"
        )),
        TaskNodeState::Blocked {
            blocker: BlockerReason::WaitRedlineDecision { .. },
        } => Some(format!(
            "Node '{node_id}' is parked awaiting an owner redline decision; \
             a worker report cannot settle it"
        )),
        _ => None,
    }
}

pub fn on_worker_verified_success(
    project_path: &str,
    dag_revision: u64,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    completed_node_id: &str,
    worker_conv_id: String,
    landed_sha: Option<String>,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Result<TransitionEffects, String> {
    {
        let node = nodes
            .get_mut(completed_node_id)
            .ok_or_else(|| format!("Node '{completed_node_id}' not found"))?;
        if let Some(refusal) = stale_worker_report_refusal(completed_node_id, &node.state) {
            return Err(refusal);
        }
        node.state = TaskNodeState::Succeeded {
            worker_conv_id,
            landed_sha,
            completed_at_ms: now_ms,
            note: None,
        };
    }

    refresh_dependency_blockers(nodes);
    let spawn_commands = pump_ready_frontier(project_path, nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(dag_revision, nodes);

    Ok(TransitionEffects {
        spawn_commands,
        abort_commands: Vec::new(),
        coordinator_wake,
    })
}

pub fn on_worker_verification_failed(
    project_path: &str,
    dag_revision: u64,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    failed_node_id: &str,
    error_code: String,
    error_summary: String,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Result<TransitionEffects, String> {
    let mut exhausted_wake = None;
    {
        let node = nodes
            .get_mut(failed_node_id)
            .ok_or_else(|| format!("Node '{failed_node_id}' not found"))?;
        if let Some(refusal) = stale_worker_report_refusal(failed_node_id, &node.state) {
            return Err(refusal);
        }
        if node.retry_count < node.max_retries {
            node.retry_count += 1;
            node.resolved_decision_notes.push(format!(
                "[RETRY_{}_FAILURE_CONTEXT]: {}",
                node.retry_count, error_summary
            ));
            node.state = TaskNodeState::Blocked {
                blocker: BlockerReason::WaitWorkerSlotQuota {
                    active_workers: 0,
                    max_parallel_slots,
                },
            };
        } else {
            node.state = TaskNodeState::Failed {
                error_code,
                error_summary: error_summary.clone(),
                failed_at_ms: now_ms,
            };
            exhausted_wake = Some(CoordinatorWakeSignal::NodeExhaustedRetries {
                dag_revision,
                failed_node_id: failed_node_id.to_owned(),
                error_summary,
            });
        }
    }

    refresh_dependency_blockers(nodes);
    let spawn_commands = pump_ready_frontier(project_path, nodes, max_parallel_slots, now_ms);
    let coordinator_wake =
        exhausted_wake.or_else(|| evaluate_coordinator_wake_if_settled(dag_revision, nodes));

    Ok(TransitionEffects {
        spawn_commands,
        abort_commands: Vec::new(),
        coordinator_wake,
    })
}

/// 当节点因 L3 高危红线挂起时：立即让出并发槽位，并当场补位拉起其他无依赖就绪任务！
pub fn park_node_for_redline(
    project_path: &str,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    decision_id: String,
    expires_at_ms: i64,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Result<TransitionEffects, String> {
    let mut abort_commands = Vec::new();
    {
        let node = nodes
            .get_mut(node_id)
            .ok_or_else(|| format!("Node '{node_id}' not found"))?;
        if node.state.is_terminal() {
            // A late park effect cannot un-settle work that already landed.
            return Err(format!(
                "Node '{node_id}' is already settled ({:?}); it cannot be parked for a redline",
                node.state
            ));
        }
        if let TaskNodeState::Running { worker_conv_id, .. } = &node.state {
            abort_commands.push(AbortWorkerCommand {
                node_id: node_id.to_owned(),
                worker_conv_id: worker_conv_id.clone(),
                reason: format!("Parked awaiting L3 redline decision {decision_id}"),
            });
        }
        node.state = TaskNodeState::Blocked {
            blocker: BlockerReason::WaitRedlineDecision {
                decision_id,
                expires_at_ms,
            },
        };
    }

    let spawn_commands = pump_ready_frontier(project_path, nodes, max_parallel_slots, now_ms);
    Ok(TransitionEffects {
        spawn_commands,
        abort_commands,
        coordinator_wake: None,
    })
}

/// 当老板在收件箱点击确认、或红线超时触发自动兜底动作时：自动恢复或安全跳过该分支，并立即泵送下游！
pub fn apply_redline_resolution_to_dag(
    project_path: &str,
    dag_revision: u64,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    node_id: &str,
    resolution: RedlineNodeResolution,
    max_parallel_slots: usize,
    now_ms: i64,
) -> Result<TransitionEffects, String> {
    {
        let node = nodes
            .get_mut(node_id)
            .ok_or_else(|| format!("Node '{node_id}' not found"))?;
        if node.state.is_terminal() {
            // A decision that arrives after the node already settled — because
            // the owner retracted the subtree while the inbox click was in
            // flight — must not rewrite the settled outcome or its audit note.
            return Err(format!(
                "Node '{node_id}' is already settled ({:?}); a redline resolution cannot revise it",
                node.state
            ));
        }
        match resolution {
            RedlineNodeResolution::ProceedWithOption { chosen_label } => {
                node.resolved_decision_notes
                    .push(format!("[OWNER_APPROVED_REDLINE]: {chosen_label}"));
                node.state = TaskNodeState::Blocked {
                    blocker: BlockerReason::WaitWorkerSlotQuota {
                        active_workers: 0,
                        max_parallel_slots,
                    },
                };
            }
            RedlineNodeResolution::SkipAsSafeNoop { fallback_note } => {
                node.state = TaskNodeState::Succeeded {
                    worker_conv_id: "system:redline-timeout-noop".into(),
                    landed_sha: None,
                    completed_at_ms: now_ms,
                    note: Some(fallback_note),
                };
            }
            RedlineNodeResolution::CancelHighRiskBranch { reason } => {
                node.state = TaskNodeState::Cancelled {
                    reason,
                    cancelled_at_ms: now_ms,
                };
            }
        }
    }

    refresh_dependency_blockers(nodes);
    let spawn_commands = pump_ready_frontier(project_path, nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(dag_revision, nodes);

    Ok(TransitionEffects {
        spawn_commands,
        abort_commands: Vec::new(),
        coordinator_wake,
    })
}

/// 一键撤回某条 `directive_id` 派生的所有活跃节点，释放槽位补位其他工作
pub fn cancel_directive_subtree(
    project_path: &str,
    dag_revision: u64,
    nodes: &mut BTreeMap<String, DagTaskNode>,
    directive_id: &str,
    reason: &str,
    max_parallel_slots: usize,
    now_ms: i64,
) -> TransitionEffects {
    let mut abort_commands = Vec::new();
    for node in nodes.values_mut() {
        if node.source_directive_id.as_deref() == Some(directive_id) && !node.state.is_terminal() {
            if let TaskNodeState::Running { worker_conv_id, .. }
            | TaskNodeState::Verifying { worker_conv_id, .. } = &node.state
            {
                abort_commands.push(AbortWorkerCommand {
                    node_id: node.node_id.clone(),
                    worker_conv_id: worker_conv_id.clone(),
                    reason: reason.to_owned(),
                });
            }
            node.state = TaskNodeState::Cancelled {
                reason: reason.to_owned(),
                cancelled_at_ms: now_ms,
            };
        }
    }

    refresh_dependency_blockers(nodes);
    let spawn_commands = pump_ready_frontier(project_path, nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(dag_revision, nodes);

    TransitionEffects {
        spawn_commands,
        abort_commands,
        coordinator_wake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology_tracker::build_topology_board_snapshot;

    fn spec(id: &str, deps: Vec<&str>, reads: Vec<&str>, writes: Vec<&str>) -> NodeInputSpec {
        NodeInputSpec {
            node_id: id.into(),
            title: id.into(),
            prompt_spec: format!("Implement {id}"),
            depends_on: deps.into_iter().map(String::from).collect(),
            read_scopes: reads.into_iter().map(String::from).collect(),
            write_scopes: writes.into_iter().map(String::from).collect(),
            allow_repo_wide_write: false,
            allow_barrier_dep: false,
            acceptance_checks: vec!["cargo test".into()],
            model: None,
            max_retries: 1,
        }
    }

    #[test]
    fn rejects_spurious_serial_edge_when_scopes_have_zero_dataflow_overlap() {
        let bad_specs = vec![
            spec(
                "backend-auth",
                vec![],
                vec![],
                vec!["packages/tofu-server/src/auth"],
            ),
            // frontend-theme 既不读也不写 backend-auth 的目录，却声明依赖它 -> 必须打回！
            spec(
                "frontend-theme",
                vec!["backend-auth"],
                vec!["frontend/src/styles"],
                vec!["frontend/src/theme"],
            ),
        ];
        let err = compile_dag_plan(1, None, bad_specs).unwrap_err();
        assert!(err.contains("Spurious serial edge"));
    }

    #[test]
    fn diamond_dag_saturates_parallel_slots_and_auto_isolates_overlapping_writes() {
        let specs = vec![
            spec("w0-contract", vec![], vec![], vec!["contracts/board.json"]),
            spec(
                "w1-rust",
                vec!["w0-contract"],
                vec!["contracts/board.json"],
                vec!["packages/tofu-project/src"],
            ),
            spec(
                "w1-ts-a",
                vec!["w0-contract"],
                vec!["contracts/board.json"],
                vec!["frontend/src/studio"],
            ),
            // 与 w1-ts-a 存在子路径写重叠，但无依赖 -> 必须同时发车并自动切 IsolatedTaskWorktree！
            spec(
                "w1-ts-b",
                vec!["w0-contract"],
                vec!["contracts/board.json"],
                vec!["frontend/src/studio/cards.ts"],
            ),
            spec(
                "w2-verify",
                vec!["w1-rust", "w1-ts-a", "w1-ts-b"],
                vec!["packages/tofu-project/src", "frontend/src/studio"],
                vec!["benchmarks/agent_e2e_eval/src"],
            ),
        ];

        let mut nodes = compile_dag_plan(1, Some("dir:1".into()), specs).expect("valid DAG");
        let w0 = pump_ready_frontier("/repo", &mut nodes, 4, 1_000);
        assert_eq!(w0.len(), 1);
        assert_eq!(w0[0].node_id, "w0-contract");

        // Wave 0 完成瞬间：不唤醒 L1，3 个 Wave 1 任务在同一毫秒全部拉起！
        let eff = on_worker_verified_success(
            "/repo",
            1,
            &mut nodes,
            "w0-contract",
            "conv-0".into(),
            Some("sha0".into()),
            4,
            2_000,
        )
        .expect("wave 1 pumped");

        assert!(eff.coordinator_wake.is_none());
        assert_eq!(eff.spawn_commands.len(), 3);

        let iso_map: BTreeMap<String, WriteIsolationMode> = eff
            .spawn_commands
            .iter()
            .map(|c| (c.node_id.clone(), c.isolation.clone()))
            .collect();
        assert_eq!(
            iso_map["w1-rust"],
            WriteIsolationMode::SharedCheckoutDisjoint
        );
        assert_eq!(
            iso_map["w1-ts-a"],
            WriteIsolationMode::SharedCheckoutDisjoint
        );
        assert!(matches!(
            iso_map["w1-ts-b"],
            WriteIsolationMode::IsolatedTaskWorktree { .. }
        ));

        let board = build_topology_board_snapshot(1, &nodes, 3);
        assert_eq!(board.saturation.saturation_pct, 100);
        assert_eq!(board.saturation.isolated_worktrees_active, 1);
    }

    #[test]
    fn parking_redline_node_immediately_frees_slot_for_queued_sibling() {
        let specs = vec![
            spec("n1", vec![], vec![], vec!["dir_a"]),
            spec("n2", vec![], vec![], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        // 并发槽位仅设 1：先发车 n1，n2 处于 WaitWorkerSlotQuota
        let c1 = pump_ready_frontier("/repo", &mut nodes, 1, 1_000);
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].node_id, "n1");

        // n1 触碰 L3 红线挂起 -> 立即释放唯一槽位，当场自动拉起 n2！
        let park_eff = park_node_for_redline(
            "/repo",
            &mut nodes,
            "n1",
            "dec:red1".into(),
            99_000,
            1,
            2_000,
        )
        .unwrap();
        assert_eq!(park_eff.spawn_commands.len(), 1);
        assert_eq!(park_eff.spawn_commands[0].node_id, "n2");
    }

    #[test]
    fn watchdog_requeues_stalled_worker_then_exhausts_retries() {
        let specs = vec![spec("n1", vec![], vec![], vec!["dir_a"])];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        let spawns = pump_ready_frontier("/repo", &mut nodes, 2, 1_000);
        assert_eq!(spawns.len(), 1);
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            "n1",
            "conv-1".into(),
            "attempt-1".into(),
            1_000,
        )
        .unwrap();

        // A step-level heartbeat extends the lease without losing the step count.
        crate::topology_tracker::record_worker_step_heartbeat(
            &mut nodes,
            "n1",
            Some("run_command".into()),
            2,
            120_000,
        )
        .unwrap();
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 200_000);
        assert!(report.requeued_node_ids.is_empty());
        assert_eq!(report.abort_conv_ids.len(), 0);

        // Past the renewed lease the worker is re-queued once (max_retries = 1).
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 320_000);
        assert_eq!(report.requeued_node_ids, vec!["n1".to_string()]);
        assert_eq!(report.abort_conv_ids, vec!["conv-1".to_string()]);
        let respawned = pump_ready_frontier("/repo", &mut nodes, 2, 320_001);
        assert_eq!(respawned.len(), 1);
        assert_eq!(respawned[0].node_id, "n1");
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            "n1",
            "conv-2".into(),
            "attempt-2".into(),
            320_001,
        )
        .unwrap();

        // The second stall exhausts retries into a permanent failure.
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 600_000);
        assert_eq!(report.permanently_failed_node_ids, vec!["n1".to_string()]);
        assert!(nodes["n1"].state.is_terminal());
        assert!(evaluate_coordinator_wake_if_settled(1, &nodes).is_some());
    }

    #[test]
    fn failed_upstream_poisons_dependents_without_running_them() {
        let root = NodeInputSpec {
            max_retries: 0,
            ..spec("root", vec![], vec![], vec!["dir_a"])
        };
        let specs = vec![
            root,
            spec("leaf", vec!["root"], vec!["dir_a"], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        let eff = on_worker_verification_failed(
            "/repo",
            1,
            &mut nodes,
            "root",
            "TESTS_FAILED".into(),
            "cargo test failed".into(),
            2,
            2_000,
        )
        .unwrap();
        assert!(eff.spawn_commands.is_empty());
        assert!(matches!(
            eff.coordinator_wake,
            Some(CoordinatorWakeSignal::NodeExhaustedRetries { .. })
        ));
        assert!(matches!(
            nodes["leaf"].state,
            TaskNodeState::Blocked {
                blocker: BlockerReason::WaitFailedUpstream { .. }
            }
        ));
        assert!(matches!(nodes["root"].state, TaskNodeState::Failed { .. }));
    }

    #[test]
    fn a_failed_node_with_retry_budget_stays_queued_and_respawns() {
        let specs = vec![
            spec("root", vec![], vec![], vec!["dir_a"]),
            spec("leaf", vec!["root"], vec!["dir_a"], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        let eff = on_worker_verification_failed(
            "/repo",
            1,
            &mut nodes,
            "root",
            "TESTS_FAILED".into(),
            "cargo test failed".into(),
            2,
            2_000,
        )
        .unwrap();
        assert_eq!(
            nodes["root"].state,
            TaskNodeState::Admitting {
                admitted_at_ms: 2_000,
                isolation: WriteIsolationMode::SharedCheckoutDisjoint,
                spawn_idempotency_key: compute_spawn_idempotency_key("/repo", 1, "root", 1),
            }
        );
        assert_eq!(eff.spawn_commands.len(), 1);
        assert_eq!(eff.spawn_commands[0].node_id, "root");
        assert!(eff.coordinator_wake.is_none());
        // The retry context is frozen into the next worker's prompt.
        assert!(eff.spawn_commands[0]
            .frozen_task_prompt
            .contains("[RETRY_1_FAILURE_CONTEXT]"));
    }

    #[test]
    fn reconciling_a_revision_preserves_succeeded_work_and_aborts_preempted_workers() {
        let mut nodes = compile_dag_plan(
            1,
            None,
            vec![
                spec("keep", vec![], vec![], vec!["dir_a"]),
                spec("drop", vec![], vec![], vec!["dir_b"]),
            ],
        )
        .unwrap();
        let spawns = pump_ready_frontier("/repo", &mut nodes, 2, 1_000);
        assert_eq!(spawns.len(), 2);
        on_worker_verified_success(
            "/repo",
            1,
            &mut nodes,
            "keep",
            "conv-k".into(),
            None,
            2,
            1_000,
        )
        .unwrap();
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            "drop",
            "conv-d".into(),
            "attempt-d".into(),
            1_000,
        )
        .unwrap();

        // Same fingerprint for "keep" -> preserved Succeeded; "drop" disappears ->
        // its worker is aborted, and the new node is pumped immediately.
        let (next, effects) = reconcile_dag_revision(
            "/repo",
            &nodes,
            2,
            None,
            vec![
                spec("keep", vec![], vec![], vec!["dir_a"]),
                spec("new", vec![], vec![], vec!["dir_c"]),
            ],
            4,
            3_000,
        )
        .unwrap();
        assert!(matches!(
            next["keep"].state,
            TaskNodeState::Succeeded { .. }
        ));
        assert_eq!(effects.abort_commands.len(), 1);
        assert_eq!(effects.abort_commands[0].node_id, "drop");
        assert_eq!(effects.spawn_commands.len(), 1);
        assert_eq!(effects.spawn_commands[0].node_id, "new");
        assert_eq!(
            effects.spawn_commands[0].frozen_task_prompt,
            "Implement new"
        );
    }

    #[test]
    fn redline_resolution_unlocks_fallback_and_cancel_paths() {
        let specs = vec![
            spec("n1", vec![], vec![], vec!["dir_a"]),
            spec("n2", vec!["n1"], vec!["dir_a"], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        pump_ready_frontier("/repo", &mut nodes, 1, 1_000);
        park_node_for_redline("/repo", &mut nodes, "n1", "dec:x".into(), 60_000, 1, 2_000).unwrap();
        // The safe-noop fallback marks n1 succeeded and releases n2.
        let eff = apply_redline_resolution_to_dag(
            "/repo",
            1,
            &mut nodes,
            "n1",
            RedlineNodeResolution::SkipAsSafeNoop {
                fallback_note: "kept column".into(),
            },
            2,
            70_000,
        )
        .unwrap();
        assert_eq!(eff.spawn_commands.len(), 1);
        assert_eq!(eff.spawn_commands[0].node_id, "n2");

        // A cancelled branch poisons its dependents instead of running them.
        let specs = vec![
            spec("root", vec![], vec![], vec!["dir_a"]),
            spec("leaf", vec!["root"], vec!["dir_a"], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        pump_ready_frontier("/repo", &mut nodes, 2, 1_000);
        let eff = apply_redline_resolution_to_dag(
            "/repo",
            1,
            &mut nodes,
            "root",
            RedlineNodeResolution::CancelHighRiskBranch {
                reason: "owner refused".into(),
            },
            2,
            2_000,
        )
        .unwrap();
        assert!(eff.spawn_commands.is_empty());
        assert!(matches!(
            nodes["leaf"].state,
            TaskNodeState::Blocked {
                blocker: BlockerReason::WaitFailedUpstream { .. }
            }
        ));
        // No runnable work remains (root is Cancelled and leaf is poisoned by
        // WaitFailedUpstream), so the coordinator must be woken instead of
        // stranding the project silently.
        assert!(matches!(
            eff.coordinator_wake,
            Some(CoordinatorWakeSignal::DagAllTerminal {
                dag_revision: 1,
                succeeded_count: 0,
                failed_count: 0,
                cancelled_count: 2,
            })
        ));
    }

    #[test]
    fn verifying_stall_is_reaped_by_watchdog_after_lease_ttl() {
        let mut nodes =
            compile_dag_plan(1, None, vec![spec("n1", vec![], vec![], vec!["dir_a"])]).unwrap();
        pump_ready_frontier("/repo", &mut nodes, 2, 1_000);
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            "n1",
            "conv-v1".into(),
            "attempt-v1".into(),
            1_000,
        )
        .unwrap();
        on_worker_code_complete(&mut nodes, "n1", Some("a".repeat(40)), 2_000).unwrap();

        // Still within DEFAULT_WORKER_LEASE_TTL_MS -> untouched.
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 100_000);
        assert!(report.requeued_node_ids.is_empty());
        assert!(report.permanently_failed_node_ids.is_empty());

        // Past lease TTL -> requeued on first stall (max_retries = 1).
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 200_000);
        assert_eq!(report.requeued_node_ids, vec!["n1".to_string()]);
        assert_eq!(report.abort_conv_ids, vec!["conv-v1".to_string()]);

        // Re-enter Verifying and stall a second time -> permanent VERIFICATION_STALLED failure.
        pump_ready_frontier("/repo", &mut nodes, 2, 200_001);
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            "n1",
            "conv-v2".into(),
            "attempt-v2".into(),
            200_001,
        )
        .unwrap();
        on_worker_code_complete(&mut nodes, "n1", Some("b".repeat(40)), 201_000).unwrap();
        let report = crate::topology_tracker::sweep_stalled_workers(&mut nodes, 400_000);
        assert_eq!(report.permanently_failed_node_ids, vec!["n1".to_string()]);
        assert!(matches!(
            &nodes["n1"].state,
            TaskNodeState::Failed { error_code, .. } if error_code == "VERIFICATION_STALLED"
        ));
    }

    #[test]
    fn cancelling_a_directive_subtree_frees_slots_and_reports_terminal_graph() {
        let specs = vec![
            spec("a", vec![], vec![], vec!["dir_a"]),
            spec("b", vec![], vec![], vec!["dir_b"]),
        ];
        let mut nodes = compile_dag_plan(1, Some("dir:1".into()), specs).unwrap();
        let spawns = pump_ready_frontier("/repo", &mut nodes, 1, 1_000);
        assert_eq!(spawns.len(), 1);
        crate::topology_tracker::mark_worker_running(
            &mut nodes,
            &spawns[0].node_id,
            "conv-a".into(),
            "attempt-a".into(),
            1_000,
        )
        .unwrap();

        let eff = cancel_directive_subtree(
            "/repo",
            1,
            &mut nodes,
            "dir:1",
            "owner revoked the directive",
            1,
            2_000,
        );
        assert_eq!(eff.abort_commands.len(), 1);
        // Every node of the revoked directive is cancelled, no new work starts.
        assert!(nodes.values().all(|n| n.state.is_terminal()));
        assert!(eff.spawn_commands.is_empty());
        assert!(matches!(
            eff.coordinator_wake,
            Some(CoordinatorWakeSignal::DagAllTerminal {
                cancelled_count: 2,
                ..
            })
        ));
    }

    #[test]
    fn project_context_fingerprint_tracks_revision_and_node_specs() {
        let mut nodes = compile_dag_plan(
            1,
            None,
            vec![
                spec("a", vec![], vec![], vec!["dir_a"]),
                spec("b", vec![], vec![], vec!["dir_b"]),
            ],
        )
        .unwrap();
        let base = compute_project_context_sha256(1, &nodes);
        assert_eq!(base.len(), 64);
        assert_eq!(base, compute_project_context_sha256(1, &nodes));
        assert_ne!(base, compute_project_context_sha256(2, &nodes));
        // A spec change (not a state change) moves the context.
        nodes.get_mut("a").unwrap().spec_fingerprint = "changed".into();
        assert_ne!(base, compute_project_context_sha256(1, &nodes));
        // A pure state transition does not.
        let before = compute_project_context_sha256(1, &nodes);
        nodes.get_mut("b").unwrap().state = TaskNodeState::Succeeded {
            worker_conv_id: "c".into(),
            landed_sha: None,
            completed_at_ms: 1,
            note: None,
        };
        assert_eq!(before, compute_project_context_sha256(1, &nodes));
    }

    #[test]
    fn spec_fingerprint_is_stable_and_derived_from_every_frozen_field() {
        let base = spec("n", vec![], vec!["r"], vec!["w"]);
        let fp = compute_spec_fingerprint(&base);
        assert_eq!(fp.len(), 32);
        assert_eq!(fp, compute_spec_fingerprint(&base));
        let changed = NodeInputSpec {
            prompt_spec: "Implement something else".into(),
            ..base.clone()
        };
        assert_ne!(fp, compute_spec_fingerprint(&changed));
        assert_eq!(
            compute_spawn_idempotency_key("/repo", 1, "n", 0),
            compute_spawn_idempotency_key("/repo", 1, "n", 0)
        );
        assert_ne!(
            compute_spawn_idempotency_key("/repo", 1, "n", 0),
            compute_spawn_idempotency_key("/repo", 1, "n", 1)
        );
    }

    #[test]
    fn frontier_matches_pairwise_arbitration_across_slot_boundaries() {
        let scopes = [
            "lib/file",
            "lib.d",
            "lib",
            "lib/a",
            "liberties",
            "lib.d/file",
            "lib/a",
            "",
            "docs",
        ];
        let specs = scopes
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let mut n = spec(&format!("n{i}"), vec![], vec![], vec![path]);
                n.allow_repo_wide_write = path.is_empty();
                n
            })
            .chain([spec("read", vec![], vec![], vec![])])
            .collect();
        let mut nodes = compile_dag_plan(4, None, specs).unwrap();
        let mut writers = vec![];
        for slots in [2, 5, nodes.len()] {
            for cmd in pump_ready_frontier("/repo", &mut nodes, slots, 0) {
                assert_eq!(
                    cmd.isolation,
                    crate::write_lease_arbiter::decide_write_isolation(
                        4,
                        &cmd.node_id,
                        &cmd.write_scopes,
                        &writers
                    ),
                    "{}",
                    cmd.node_id
                );
                writers.push((cmd.node_id, cmd.write_scopes));
            }
            assert_eq!(writers.len(), slots);
        }
    }

    #[test]
    #[ignore = "manual performance probe"]
    fn bench_disjoint_frontier() {
        let specs = (0..4096)
            .map(|i| spec(&format!("n{i}"), vec![], vec![], vec![&format!("src/m{i}")]))
            .collect();
        let mut nodes = compile_dag_plan(1, None, specs).unwrap();
        let start = std::time::Instant::now();
        let commands = pump_ready_frontier("/repo", &mut nodes, usize::MAX, 0);
        eprintln!("disjoint frontier {} {:?}", commands.len(), start.elapsed());
        assert_eq!(commands.len(), nodes.len());
        assert!(commands
            .iter()
            .all(|c| c.isolation == WriteIsolationMode::SharedCheckoutDisjoint));
    }

    #[test]
    fn dag_compilation_imposes_no_arbitrary_node_count_ceiling() {
        let specs: Vec<NodeInputSpec> = (0..256)
            .map(|idx| {
                spec(
                    &format!("n{idx:03}"),
                    vec![],
                    vec![],
                    vec![&format!("dir_{idx:03}")],
                )
            })
            .collect();
        let compiled = compile_dag_plan(1, None, specs).unwrap();
        assert_eq!(compiled.len(), 256);
    }

    #[test]
    fn deep_diamond_dag_saturates_critical_path_weight_without_overflow() {
        // Each diamond layer doubles path-sum weight: 34 layers exceeds u32::MAX.
        let mut specs = vec![spec("j0", vec![], vec![], vec![])];
        for i in 0..34 {
            let prev = format!("j{i}");
            let left = format!("l{i}");
            let right = format!("r{i}");
            let join = format!("j{}", i + 1);
            specs.push(spec(&left, vec![&prev], vec![], vec![]));
            specs.push(spec(&right, vec![&prev], vec![], vec![]));
            specs.push(spec(&join, vec![&left, &right], vec![], vec![]));
        }
        let compiled = compile_dag_plan(1, None, specs).expect("diamond DAG must not overflow");
        assert_eq!(compiled["j0"].critical_path_weight, u32::MAX);
        assert_eq!(compiled["j34"].critical_path_weight, 0);
    }
}
