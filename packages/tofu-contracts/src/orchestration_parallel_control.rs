//! Shared proof of passive sequential forks with independently enclosed inner arms.
//!
//! The execution planner and durable completion authorities use the same
//! authored topology, start context, merge semantics, and replay event.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

pub struct ParallelControl<'a> {
    pub start_id: &'a str,
    pub stages: Vec<PassiveForkStage<'a>>,
    start: &'a Value,
}

pub struct PassiveForkStage<'a> {
    pub fork: PassiveFork<'a>,
    pub boundary: &'a str,
    pub nested: Vec<PassiveNestedArm<'a>>,
}

pub struct PassiveNestedArm<'a> {
    pub arm_id: &'a str,
    pub forks: Vec<PassiveFork<'a>>,
}

impl ParallelControl<'_> {
    pub fn events(&self) -> impl Iterator<Item = Value> + '_ {
        self.stages.iter().flat_map(|stage| {
            std::iter::once(stage.fork.event()).chain(
                stage
                    .nested
                    .iter()
                    .flat_map(|arm| arm.forks.iter().map(PassiveFork::event)),
            )
        })
    }

    pub fn context_fits(&self, context: &str) -> bool {
        (self.stages.len() == 1 && self.stages[0].nested.is_empty())
            || repeated_context_fits(context, self.copies())
    }

    pub fn matches_final(&self, input: &str, stored: &str) -> bool {
        let context = start_context(input, self.start);
        self.context_fits(context) && matches_context_copies(context, self.copies(), stored)
    }

    fn copies(&self) -> Option<usize> {
        self.stages.iter().try_fold(1_usize, |copies, stage| {
            let stage_copies =
                stage
                    .nested
                    .iter()
                    .try_fold(stage.fork.repeated_copies(1)?, |copies, arm| {
                        let arm_copies = arm.forks.iter().try_fold(1_usize, |copies, fork| {
                            copies.checked_mul(fork.repeated_copies(1)?)
                        })?;
                        // The outer merge already counts one output per arm.
                        copies.checked_add(arm_copies - 1)
                    })?;
            copies.checked_mul(stage_copies)
        })
    }
}

pub struct PassiveFork<'a> {
    pub fork_id: &'a str,
    pub join_id: &'a str,
    pub branches: Vec<&'a str>,
}

impl PassiveFork<'_> {
    pub fn event(&self) -> Value {
        json!({"type":"parallel_start","node_id":self.fork_id,"branches":self.branches.len()})
    }

    pub fn merge_context(&self, context: &str) -> String {
        // Passive barriers return the input context. A join appends each
        // branch result in authored order, including repeated bytes.
        merge_outputs(context, std::iter::repeat_n(context, self.branches.len()))
    }

    pub(crate) fn repeated_copies(&self, iterations: u32) -> Option<usize> {
        (self.branches.len() + 1).checked_pow(iterations)
    }

    pub(crate) fn matches_repeated_context(
        &self,
        context: &str,
        iterations: u32,
        stored: &str,
    ) -> bool {
        matches_context_copies(context, self.repeated_copies(iterations), stored)
    }

    pub fn matches_context(&self, context: &str, stored: &str) -> bool {
        self.matches_repeated_context(context, 1, stored)
    }
}

fn matches_context_copies(context: &str, copies: Option<usize>, stored: &str) -> bool {
    if context.is_empty() {
        return stored.is_empty();
    }
    let Some(copies) = copies else {
        return false;
    };
    merged_parts(context, std::iter::repeat_n(context, copies - 1))
        .try_fold(stored, |rest, part| rest.strip_prefix(part))
        == Some("")
}

/// Check the escaped final field against the existing Run state envelope
/// before allocating any of the merged contexts.
pub(crate) fn repeated_context_fits(context: &str, copies: Option<usize>) -> bool {
    if context.is_empty() {
        return true;
    }
    let quoted = serde_json::to_string(context).expect("strings serialize");
    let escaped_bytes = quoted.len() - 2;
    copies
        .and_then(|copies| (escaped_bytes + 4).checked_mul(copies))
        // Remove one escaped separator and restore the surrounding quotes.
        .is_some_and(|bytes| bytes - 2 < maximum_run_state_bytes())
}

pub fn start_context<'a>(input: &'a str, start: &'a Value) -> &'a str {
    if input.trim().is_empty() {
        if let Some(seed) = start["params"]["seed"]
            .as_str()
            .filter(|seed| !seed.trim().is_empty())
        {
            return seed;
        }
    }
    input
}

pub fn merge_outputs<'a>(context: &'a str, outputs: impl IntoIterator<Item = &'a str>) -> String {
    merged_parts(context, outputs).collect()
}

fn merged_parts<'a>(
    context: &'a str,
    outputs: impl IntoIterator<Item = &'a str>,
) -> impl Iterator<Item = &'a str> {
    let mut empty = context.is_empty();
    std::iter::once(context).chain(outputs.into_iter().flat_map(move |output| {
        let separator = if empty { "" } else { "\n\n" };
        empty &= output.is_empty();
        [separator, output]
    }))
}

pub fn plan<'a>(definition: &'a Map<String, Value>) -> Option<ParallelControl<'a>> {
    let mut by_id = HashMap::new();
    let (mut start, mut stop) = (None, None);
    for node in definition.get("nodes")?.as_array()? {
        let id = node["id"].as_str().filter(|id| !id.is_empty())?;
        if node["type"] != "control" || by_id.insert(id, node).is_some() {
            return None;
        }
        match node["kind"].as_str()? {
            "start" if start.replace(id).is_none() => {}
            "stop" if stop.replace(id).is_none() => {}
            "barrier" | "parallel" => {}
            _ => return None,
        }
    }
    let (start, stop) = (start?, stop?);
    let mut edges = HashSet::new();
    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in definition.get("edges")?.as_array()? {
        let (from, to) = (edge["from"].as_str()?, edge["to"].as_str()?);
        if !by_id.contains_key(from) || !by_id.contains_key(to) || !edges.insert((from, to)) {
            return None;
        }
        forward.entry(from).or_default().push(to);
    }
    if forward.contains_key(stop) {
        return None;
    }
    let topology = PassiveTopology {
        by_id,
        forward,
        stop,
    };
    let mut prefix = topology.path_to_boundary(start, stop)?;
    let mut current = prefix.pop()?;
    let mut visited: HashSet<_> = prefix.into_iter().collect();
    let mut stages = Vec::new();
    while current != stop {
        let (stage, region) = topology.stage(current)?;
        if region.into_iter().any(|id| !visited.insert(id)) {
            return None;
        }
        current = stage.boundary;
        stages.push(stage);
    }
    if stages.is_empty() || !visited.insert(stop) || visited.len() != topology.by_id.len() {
        return None;
    }
    Some(ParallelControl {
        start_id: start,
        stages,
        start: topology.by_id[start],
    })
}

struct PassiveTopology<'a> {
    by_id: HashMap<&'a str, &'a Value>,
    forward: HashMap<&'a str, Vec<&'a str>>,
    stop: &'a str,
}

impl<'a> PassiveTopology<'a> {
    fn path_to_boundary(&self, start: &'a str, end: &str) -> Option<Vec<&'a str>> {
        linear_path(&self.forward, start, |id| {
            id == end || self.by_id[id]["kind"] == "parallel"
        })
    }

    fn stage(&self, id: &'a str) -> Option<(PassiveForkStage<'a>, HashSet<&'a str>)> {
        if let Some((fork, boundary, region)) = self.passive_region(id, self.stop) {
            return Some((
                PassiveForkStage {
                    fork,
                    boundary,
                    nested: Vec::new(),
                },
                region,
            ));
        }
        self.nested_stage(id, self.forward.get(id)?)
    }

    fn passive_region(
        &self,
        id: &'a str,
        end: &'a str,
    ) -> Option<(PassiveFork<'a>, &'a str, HashSet<&'a str>)> {
        let entry = *self.forward.get(id)?.first()?;
        let boundary = *self.path_to_boundary(entry, end)?.last()?;
        let (fork, mut region) = fork_region(&self.by_id, &self.forward, id, boundary)?;
        region.remove(boundary);
        region
            .iter()
            .all(|node| *node == id || self.by_id[node]["kind"] == "barrier")
            .then_some((fork, boundary, region))
    }

    fn nested_stage(
        &self,
        id: &'a str,
        branches: &[&'a str],
    ) -> Option<(PassiveForkStage<'a>, HashSet<&'a str>)> {
        if branches.len() < 2 {
            return None;
        }
        let join = self.outer_join(branches)?;
        let mut owned = HashSet::from([id]);
        let mut nested = Vec::new();
        for &arm_id in branches {
            let mut prefix = self.path_to_boundary(arm_id, join)?;
            let mut boundary = prefix.pop()?;
            self.claim_barriers(prefix, &mut owned)?;
            let mut forks = Vec::new();
            while boundary != join {
                let (fork, next, region) = self.passive_region(boundary, join)?;
                if fork.join_id == join || region.into_iter().any(|id| !owned.insert(id)) {
                    return None;
                }
                forks.push(fork);
                boundary = next;
            }
            if !forks.is_empty() {
                nested.push(PassiveNestedArm { arm_id, forks });
            }
        }
        if nested.is_empty() {
            return None;
        }
        let mut continuation = self.path_to_boundary(join, self.stop)?;
        let boundary = continuation.pop()?;
        self.claim_barriers(continuation, &mut owned)?;
        let fork = PassiveFork {
            fork_id: id,
            join_id: join,
            branches: branches.to_vec(),
        };
        Some((
            PassiveForkStage {
                fork,
                boundary,
                nested,
            },
            owned,
        ))
    }

    fn claim_barriers(
        &self,
        nodes: impl IntoIterator<Item = &'a str>,
        owned: &mut HashSet<&'a str>,
    ) -> Option<()> {
        nodes
            .into_iter()
            .all(|id| self.by_id[id]["kind"] == "barrier" && owned.insert(id))
            .then_some(())
    }

    fn outer_join(&self, branches: &[&'a str]) -> Option<&'a str> {
        let reachable = |entry: &'a str| {
            let mut queue = VecDeque::from([entry]);
            let mut visited = HashSet::new();
            let mut ordered = Vec::new();
            while let Some(id) = queue.pop_front() {
                if id != self.stop && visited.insert(id) {
                    ordered.push(id);
                    queue.extend(self.forward.get(id).into_iter().flatten().copied());
                }
            }
            ordered
        };
        let (first, remaining) = branches.split_first()?;
        let others = remaining
            .iter()
            .map(|entry| reachable(entry).into_iter().collect::<HashSet<_>>())
            .collect::<Vec<_>>();
        // In an admissible region every path must reach the same earliest
        // barrier. The arm checks reject overlapping or bypassed candidates.
        reachable(first).into_iter().find(|id| {
            self.by_id[id]["kind"] == "barrier" && others.iter().all(|set| set.contains(id))
        })
    }
}

fn linear_path<'a>(
    forward: &HashMap<&'a str, Vec<&'a str>>,
    mut id: &'a str,
    is_target: impl Fn(&str) -> bool,
) -> Option<Vec<&'a str>> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    while seen.insert(id) {
        path.push(id);
        if is_target(id) {
            return Some(path);
        }
        let [next] = forward.get(id)?.as_slice() else {
            return None;
        };
        id = next;
    }
    None
}

/// Prove the fork, its branches, and the continuation to a verified boundary.
/// The caller proves that the rest of the graph is disjoint from this region.
pub(crate) fn fork_region<'a>(
    by_id: &HashMap<&str, &Value>,
    forward: &HashMap<&'a str, Vec<&'a str>>,
    fork: &'a str,
    end: &'a str,
) -> Option<(PassiveFork<'a>, HashSet<&'a str>)> {
    let branches = forward.get(fork)?;
    if branches.len() < 2 {
        return None;
    }
    let paths = branches
        .iter()
        .map(|entry| linear_path(forward, entry, |id| id == end))
        .collect::<Option<Vec<_>>>()?;
    let (first, rest) = paths.split_first()?;
    let join = first
        .iter()
        .copied()
        .find(|id| rest.iter().all(|path| path.contains(id)))?;
    // All paths are linear barrier chains, so this is also the nearest
    // reachable common barrier in the engine's first-branch ordering.
    if by_id.get(join)?["kind"] != "barrier" {
        return None;
    }
    let mut visited = HashSet::from([fork]);
    for path in &paths {
        for id in path.iter().copied().take_while(|id| *id != join) {
            if !visited.insert(id) {
                return None;
            }
        }
    }
    for id in linear_path(forward, join, |id| id == end)? {
        if !visited.insert(id) {
            return None;
        }
    }
    let fork = PassiveFork {
        fork_id: fork,
        join_id: join,
        branches: branches.clone(),
    };
    Some((fork, visited))
}

fn maximum_run_state_bytes() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let contract: Value =
            serde_json::from_str(include_str!("../../../contracts/tofudb_ir_v1.json"))
                .expect("valid storage contract");
        contract["logicalTables"]
            .as_array()
            .expect("storage logical tables")
            .iter()
            .find(|table| table["name"] == "orchestration_runs")
            .and_then(|table| table["maximumRunStateBytes"].as_u64())
            .expect("orchestration run state byte limit") as usize
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, kind: &str) -> Value {
        json!({"id": id, "type": "control", "kind": kind})
    }

    fn edge(from: &str, to: &str) -> Value {
        json!({"from": from, "to": to})
    }

    #[test]
    fn plans_simple_and_sequential_passive_forks_and_verifies_merged_context() {
        let def = json!({
            "nodes": [
                {"id": "s", "type": "control", "kind": "start", "params": {"seed": "seeded"}},
                node("f1", "parallel"),
                node("a1", "barrier"),
                node("b1", "barrier"),
                node("j1", "barrier"),
                node("f2", "parallel"),
                node("a2", "barrier"),
                node("b2", "barrier"),
                node("j2", "barrier"),
                node("e", "stop"),
            ],
            "edges": [
                edge("s", "f1"),
                edge("f1", "a1"), edge("f1", "b1"),
                edge("a1", "j1"), edge("b1", "j1"),
                edge("j1", "f2"),
                edge("f2", "a2"), edge("f2", "b2"),
                edge("a2", "j2"), edge("b2", "j2"),
                edge("j2", "e"),
            ]
        });
        let planned = plan(def.as_object().unwrap()).expect("valid sequential fork topology");
        assert_eq!(planned.start_id, "s");
        assert_eq!(planned.stages.len(), 2);

        let events: Vec<Value> = planned.events().collect();
        assert_eq!(
            events,
            vec![
                json!({"type": "parallel_start", "node_id": "f1", "branches": 2}),
                json!({"type": "parallel_start", "node_id": "f2", "branches": 2}),
            ]
        );

        // Two 2-branch sequential forks produce (2+1)*(2+1) = 9 copies of the start context.
        let expected_9 = std::iter::repeat_n("seeded", 9)
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(
            planned.matches_final("   ", &expected_9),
            "blank input falls back to seed"
        );
        assert!(!planned.matches_final("   ", "seeded"));

        let explicit_9 = std::iter::repeat_n("hi", 9)
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(planned.matches_final("hi", &explicit_9));
        assert!(planned.context_fits("hi"));
        assert!(planned.matches_final("", &expected_9));

        // merge_outputs handles empty context cleanly without leading separator.
        assert_eq!(merge_outputs("", ["x", "y"]), "x\n\ny");
        assert_eq!(planned.stages[0].fork.merge_context("k"), "k\n\nk\n\nk");
        assert!(planned.stages[0].fork.matches_context("k", "k\n\nk\n\nk"));
        assert!(planned.stages[0].fork.matches_context("", ""));
    }

    #[test]
    fn plans_nested_inner_fork_inside_outer_arm_and_counts_copies_accurately() {
        let def = json!({
            "nodes": [
                node("s", "start"),
                node("outer", "parallel"),
                node("arm1", "barrier"),
                node("inner", "parallel"),
                node("i1", "barrier"),
                node("i2", "barrier"),
                node("ijoin", "barrier"),
                node("arm2", "barrier"),
                node("ojoin", "barrier"),
                node("e", "stop"),
            ],
            "edges": [
                edge("s", "outer"),
                edge("outer", "arm1"), edge("outer", "arm2"),
                edge("arm1", "inner"),
                edge("inner", "i1"), edge("inner", "i2"),
                edge("i1", "ijoin"), edge("i2", "ijoin"),
                edge("ijoin", "ojoin"),
                edge("arm2", "ojoin"),
                edge("ojoin", "e"),
            ]
        });
        let planned = plan(def.as_object().unwrap()).expect("nested fork topology valid");
        assert_eq!(planned.stages.len(), 1);
        assert_eq!(planned.stages[0].nested.len(), 1);
        assert_eq!(planned.stages[0].nested[0].arm_id, "arm1");
        assert_eq!(planned.events().count(), 2);

        // Outer 2 branches = 3 copies; inner 2-branch fork expands arm1 from 1 -> 3 (+2 extra) => 5 total copies.
        let expected_5 = std::iter::repeat_n("ctx", 5)
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(planned.matches_final("ctx", &expected_5));
        assert!(!planned.matches_final("ctx", "ctx\n\nctx\n\nctx"));
    }

    #[test]
    fn rejects_invalid_topologies_agent_nodes_unreachable_nodes_and_duplicate_edges() {
        // No parallel stage at all (start -> stop).
        let linear = json!({
            "nodes": [node("s", "start"), node("e", "stop")],
            "edges": [edge("s", "e")],
        });
        assert!(plan(linear.as_object().unwrap()).is_none());

        // Non-control node rejected.
        let agent = json!({
            "nodes": [
                node("s", "start"),
                {"id": "f", "type": "agent", "kind": "worker"},
                node("e", "stop"),
            ],
            "edges": [edge("s", "f"), edge("f", "e")],
        });
        assert!(plan(agent.as_object().unwrap()).is_none());

        // Outgoing edge from stop rejected.
        let bad_stop = json!({
            "nodes": [
                node("s", "start"), node("f", "parallel"),
                node("a", "barrier"), node("b", "barrier"),
                node("j", "barrier"), node("e", "stop"),
            ],
            "edges": [
                edge("s", "f"), edge("f", "a"), edge("f", "b"),
                edge("a", "j"), edge("b", "j"), edge("j", "e"), edge("e", "s"),
            ],
        });
        assert!(plan(bad_stop.as_object().unwrap()).is_none());

        // Orphan unreachable node rejected.
        let orphan = json!({
            "nodes": [
                node("s", "start"), node("f", "parallel"),
                node("a", "barrier"), node("b", "barrier"),
                node("j", "barrier"), node("e", "stop"),
                node("orphan", "barrier"),
            ],
            "edges": [
                edge("s", "f"), edge("f", "a"), edge("f", "b"),
                edge("a", "j"), edge("b", "j"), edge("j", "e"),
            ],
        });
        assert!(plan(orphan.as_object().unwrap()).is_none());

        // Context exceeding maximumRunStateBytes rejected by repeated_context_fits.
        let huge = "x".repeat(maximum_run_state_bytes());
        assert!(!repeated_context_fits(&huge, Some(2)));
        assert!(repeated_context_fits("", None));
    }
}
