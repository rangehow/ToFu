//! DAG planning, dependency resolution, spec deduplication, blocked-descendant
//! propagation, and stateful streaming scheduler DAG state machine.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::result_format::compress_result;

/// Minimal spec metadata required for DAG topological sorting.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DagSpecNode {
    pub id: String,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Format a list of strings using Python's single-quoted list repr (`['a', 'b']`).
fn py_string_list_repr(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Kahn's algorithm topological sort with explicit cycle detection and priority tie-breaking.
///
/// Returns waves of spec IDs (matching `lib/swarm/planner.py:resolve_execution_order`).
pub fn resolve_execution_order(specs: &[DagSpecNode]) -> Result<Vec<Vec<String>>, String> {
    let mut id_order: Vec<String> = Vec::new();
    let mut id_to_spec: HashMap<String, DagSpecNode> = HashMap::new();
    for s in specs {
        if !id_to_spec.contains_key(&s.id) {
            id_order.push(s.id.clone());
        }
        id_to_spec.insert(s.id.clone(), s.clone());
    }

    let mut in_degree: HashMap<String, usize> =
        id_to_spec.keys().map(|id| (id.clone(), 0usize)).collect();
    let mut dependents: HashMap<String, Vec<String>> = HashMap::new();

    for s in specs {
        for dep_id in &s.depends_on {
            if id_to_spec.contains_key(dep_id) {
                *in_degree.entry(s.id.clone()).or_insert(0) += 1;
                dependents
                    .entry(dep_id.clone())
                    .or_default()
                    .push(s.id.clone());
            }
        }
    }

    let mut remaining: HashSet<String> = id_to_spec.keys().cloned().collect();
    let mut waves: Vec<Vec<String>> = Vec::new();

    while !remaining.is_empty() {
        let mut wave_ids: Vec<String> = id_order
            .iter()
            .filter(|sid| {
                remaining.contains(*sid) && in_degree.get(*sid).copied().unwrap_or(0) == 0
            })
            .cloned()
            .collect();

        if wave_ids.is_empty() {
            let mut cycle_ids: Vec<String> = remaining.into_iter().collect();
            cycle_ids.sort();
            return Err(format!(
                "Cycle detected in dependency graph — cannot schedule. Involved IDs: {}",
                py_string_list_repr(&cycle_ids)
            ));
        }

        // Stable sort by priority descending (matches Python list.sort(reverse=True)).
        wave_ids.sort_by(|a, b| {
            let pa = id_to_spec.get(a).map(|s| s.priority).unwrap_or(0);
            let pb = id_to_spec.get(b).map(|s| s.priority).unwrap_or(0);
            pb.cmp(&pa)
        });

        for sid in &wave_ids {
            remaining.remove(sid);
            if let Some(deps) = dependents.get(sid) {
                for dep in deps {
                    if let Some(deg) = in_degree.get_mut(dep) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
        waves.push(wave_ids);
    }

    Ok(waves)
}

/// Candidate spec summary for deduplication against live scheduler state.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DedupSpecInput {
    pub id: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub retained_agent_id: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Existing spec summary already present in completed / pending / running sets.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExistingSpecSummary {
    pub id: String,
    #[serde(default)]
    pub objective: String,
}

/// Result of deduplicating and checking dependencies of a candidate wave.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupResult {
    pub accepted_indices: Vec<usize>,
    pub dropped_indices: Vec<usize>,
    pub unknown_deps: Vec<(String, String)>,
}

/// Deduplicate candidate specs against existing completed/pending/running sets and
/// report unknown dependency warnings (matches `StreamingScheduler._accept_specs`).
pub fn dedup_specs(
    candidates: &[DedupSpecInput],
    existing: &[ExistingSpecSummary],
    has_before_enqueue: bool,
) -> DedupResult {
    let mut seen_objectives: HashSet<String> = HashSet::new();
    let mut existing_ids: HashSet<String> = HashSet::new();

    for ex in existing {
        seen_objectives.insert(ex.objective.trim().to_lowercase());
        existing_ids.insert(ex.id.clone());
    }

    let mut accepted_indices = Vec::new();
    let mut dropped_indices = Vec::new();
    let mut accepted_ids: HashSet<String> = HashSet::new();

    for (idx, s) in candidates.iter().enumerate() {
        let obj_norm = s.objective.trim().to_lowercase();
        let is_retained = !s.retained_agent_id.is_empty();
        if (has_before_enqueue || is_retained) && existing_ids.contains(&s.id) {
            dropped_indices.push(idx);
            continue;
        }
        if !is_retained && seen_objectives.contains(&obj_norm) && !existing_ids.contains(&s.id) {
            dropped_indices.push(idx);
            continue;
        }
        accepted_indices.push(idx);
        accepted_ids.insert(s.id.clone());
        seen_objectives.insert(obj_norm);
    }

    let mut all_known: HashSet<String> = existing_ids;
    all_known.extend(accepted_ids);

    let mut unknown_deps = Vec::new();
    for &idx in &accepted_indices {
        let s = &candidates[idx];
        for dep_id in &s.depends_on {
            if !all_known.contains(dep_id) {
                unknown_deps.push((s.id.clone(), dep_id.clone()));
            }
        }
    }

    DedupResult {
        accepted_indices,
        dropped_indices,
        unknown_deps,
    }
}

/// Propagate unsafe-restart blockers forward across the full spec dependency DAG.
///
/// Mirrors `MasterOrchestrator.rehydrate_in_background` blocked-descendant propagation.
pub fn propagate_blocked_descendants(
    specs: &[DagSpecNode],
    initial_blocked: &HashMap<String, (String, String)>,
) -> HashMap<String, (String, String)> {
    let mut blocked_by = initial_blocked.clone();
    let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
    for spec in specs {
        for prereq in &spec.depends_on {
            dependents
                .entry(prereq.clone())
                .or_default()
                .push(spec.id.clone());
        }
    }

    let mut frontier: Vec<String> = blocked_by.keys().cloned().collect();
    while let Some(prereq) = frontier.pop() {
        if let Some(deps) = dependents.get(&prereq) {
            let blocker = blocked_by[&prereq].clone();
            for dependent in deps {
                if !blocked_by.contains_key(dependent) {
                    blocked_by.insert(dependent.clone(), blocker.clone());
                    frontier.push(dependent.clone());
                }
            }
        }
    }
    blocked_by
}

/// Prerequisite completed entry for rendering dependency injection text.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompletedDepInfo {
    pub id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error_message: String,
    #[serde(default)]
    pub final_answer: String,
}

/// Render completed prerequisite evidence without rewriting user context
/// (matches `StreamingScheduler._inject_deps_locked`).
pub fn format_dependency_evidence(
    depends_on: &[String],
    completed: &HashMap<String, CompletedDepInfo>,
) -> Option<String> {
    if depends_on.is_empty() {
        return None;
    }
    let mut dep_results: Vec<String> = Vec::new();
    for dep_id in depends_on {
        if let Some(info) = completed.get(dep_id) {
            let mut outcome = format!("Status: {}\n", info.status);
            if !info.error_message.is_empty() {
                outcome.push_str(&format!(
                    "Error: {}\n",
                    compress_result(Some(&info.error_message), 500, "")
                ));
            }
            let obj_head: String = info.objective.chars().take(80).collect();
            let ans = compress_result(Some(&info.final_answer), 2000, "");
            dep_results.push(format!("[{}] {}:\n{}{}", info.role, obj_head, outcome, ans));
        }
    }
    if dep_results.is_empty() {
        Some(String::new())
    } else {
        Some(format!(
            "\n\nResults from prerequisite tasks:\n{}",
            dep_results.join("\n---\n")
        ))
    }
}

/// Stateful O(V + E) indexed dependency readiness tracker for `StreamingScheduler`.
#[derive(Debug, Default)]
pub struct SchedulerDagState {
    next_seq: u64,
    pending: BTreeMap<u64, String>,
    unmet: HashMap<u64, usize>,
    waiters: HashMap<String, Vec<u64>>,
    ready: BTreeSet<u64>,
    running: HashSet<String>,
    completed: HashSet<String>,
}

impl SchedulerDagState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn preload_completed(&mut self, ids: &[String]) {
        for id in ids {
            self.completed.insert(id.clone());
        }
    }

    pub fn enqueue(&mut self, spec_id: String, depends_on: &[String]) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.pending.insert(seq, spec_id);
        let mut unmet_set: HashSet<&str> = HashSet::new();
        for dep in depends_on {
            if !self.completed.contains(dep) {
                unmet_set.insert(dep.as_str());
            }
        }
        let count = unmet_set.len();
        self.unmet.insert(seq, count);
        for dep in unmet_set {
            self.waiters.entry(dep.to_owned()).or_default().push(seq);
        }
        if count == 0 {
            self.ready.insert(seq);
        }
        seq
    }

    pub fn reserve_ready(&mut self) -> Vec<(u64, String)> {
        let mut launched = Vec::new();
        let ready_seqs: Vec<u64> = self.ready.iter().copied().collect();
        self.ready.clear();
        for seq in ready_seqs {
            if let Some(spec_id) = self.pending.remove(&seq) {
                self.unmet.remove(&seq);
                self.running.insert(spec_id.clone());
                launched.push((seq, spec_id));
            }
        }
        launched
    }

    pub fn release_dependents(&mut self, spec_id: &str) {
        self.completed.insert(spec_id.to_owned());
        self.running.remove(spec_id);
        if let Some(seqs) = self.waiters.remove(spec_id) {
            for seq in seqs {
                if let Some(count) = self.unmet.get_mut(&seq) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.ready.insert(seq);
                    }
                }
            }
        }
    }

    pub fn record_completion(&mut self, spec_id: &str) -> Vec<(u64, String)> {
        self.release_dependents(spec_id);
        self.reserve_ready()
    }

    pub fn cancel_pending_spec(&mut self, spec_id: &str) -> Option<u64> {
        let found = self
            .pending
            .iter()
            .find_map(|(&seq, id)| if id == spec_id { Some(seq) } else { None });
        if let Some(seq) = found {
            self.pending.remove(&seq);
            self.unmet.remove(&seq);
            self.ready.remove(&seq);
            return Some(seq);
        }
        None
    }

    pub fn cancel_all_pending(&mut self) -> Vec<(u64, String)> {
        let cancelled: Vec<(u64, String)> = self
            .pending
            .iter()
            .map(|(&seq, id)| (seq, id.clone()))
            .collect();
        self.pending.clear();
        self.unmet.clear();
        self.waiters.clear();
        self.ready.clear();
        cancelled
    }

    pub fn drop_running(&mut self, spec_ids: &[String]) {
        for id in spec_ids {
            self.running.remove(id);
        }
    }

    pub fn counts(&self) -> Value {
        json!({
            "pending": self.pending.len(),
            "running": self.running.len(),
            "completed": self.completed.len(),
            "ready": self.ready.len(),
            "is_idle": self.pending.is_empty() && self.running.is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_waves_with_priority_and_detects_cycles() {
        let specs = vec![
            DagSpecNode {
                id: "a".into(),
                priority: 1,
                depends_on: vec![],
            },
            DagSpecNode {
                id: "b".into(),
                priority: 5,
                depends_on: vec![],
            },
            DagSpecNode {
                id: "c".into(),
                priority: 0,
                depends_on: vec!["a".into(), "b".into()],
            },
        ];
        let waves = resolve_execution_order(&specs).unwrap();
        assert_eq!(waves, vec![vec!["b", "a"], vec!["c"]]);

        let cyclic = vec![
            DagSpecNode {
                id: "x".into(),
                priority: 0,
                depends_on: vec!["y".into()],
            },
            DagSpecNode {
                id: "y".into(),
                priority: 0,
                depends_on: vec!["x".into()],
            },
        ];
        let err = resolve_execution_order(&cyclic).unwrap_err();
        assert!(err.contains("Cycle detected"));
        assert!(err.contains("['x', 'y']"));
    }

    #[test]
    fn scheduler_dag_releases_dependents_on_completion() {
        let mut dag = SchedulerDagState::new();
        dag.enqueue("a".into(), &[]);
        dag.enqueue("b".into(), &["a".into()]);
        let ready = dag.reserve_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].1, "a");
        let next = dag.record_completion("a");
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].1, "b");
    }
}
