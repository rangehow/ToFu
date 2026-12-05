//! Authored topology and journal proof for one bounded, effect-free loop.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::orchestration_parallel_control::{fork_region, start_context, PassiveFork};
use crate::orchestration_role_chain::first_edge_branch_event;

pub const DEFAULT_MAX_ITERATIONS: i64 = 10;
pub const DEFAULT_EXECUTOR_MAX_ITERATIONS: i64 = 12;
pub const MAX_ITERATIONS_REASON: &str = "max_iterations";

pub struct PassiveLoop<'a> {
    pub start_id: &'a str,
    pub loop_id: &'a str,
    pub body_id: &'a str,
    pub exit_id: &'a str,
    pub stop_id: &'a str,
    pub iterations: i64,
    pub branch: Option<PassiveBranch<'a>>,
    pub entry_fork: Option<PassiveFork<'a>>,
    pub body_fork: Option<PassiveFork<'a>>,
    pub exit_fork: Option<PassiveFork<'a>>,
    start: &'a Value,
    node_count: usize,
}

pub struct PassiveBranch<'a> {
    pub node_id: &'a str,
    pub chosen: &'a str,
    pub options: usize,
}

impl PassiveBranch<'_> {
    pub fn event(&self) -> Value {
        first_edge_branch_event(self.node_id, self.chosen, self.options)
    }
}

impl PassiveLoop<'_> {
    /// The existing persisted Run state envelope bounds the escaped final field.
    /// Check the repeated byte count before allocating any merged context.
    pub fn body_context_fits(&self, context: &str) -> bool {
        let Some(fork) = &self.body_fork else {
            return true;
        };
        if context.is_empty() {
            return true;
        }
        let quoted = serde_json::to_string(context).expect("strings serialize");
        let escaped_bytes = quoted.len() - 2;
        fork.repeated_copies(self.iterations as u32)
            .and_then(|copies| (escaped_bytes + 4).checked_mul(copies))
            // Each separator is encoded as two escaped line breaks. The final
            // string itself requires two JSON quote bytes and no leading separator.
            .is_some_and(|bytes| bytes - 2 < maximum_run_state_bytes())
    }

    pub fn verify_completion(
        &self,
        input: &str,
        final_text: &str,
        flow_start: &Value,
        middle: &[Value],
        finish: &Value,
    ) -> bool {
        let context = start_context(input, self.start);
        let matches_final = if let Some(fork) = &self.body_fork {
            self.body_context_fits(context)
                && fork.matches_repeated_context(context, self.iterations as u32, final_text)
        } else {
            self.entry_fork
                .as_ref()
                .or(self.exit_fork.as_ref())
                .map_or(final_text == context, |fork| {
                    fork.matches_context(context, final_text)
                })
        };
        if !matches_final
            || flow_start["nodes"] != self.node_count
            || finish["status"] != "completed"
            || finish["agents_run"] != 0
            || finish["lifecycle_status"] != "error"
            || finish["ok"] != false
            || finish["stop_reason"] != MAX_ITERATIONS_REASON
            || finish["outcome_category"] != "incomplete"
            || finish["finish_reason"] != "incomplete"
        {
            return false;
        }
        let middle = if let Some(fork) = &self.entry_fork {
            let Some((event, rest)) = middle.split_first() else {
                return false;
            };
            if event != &fork.event() {
                return false;
            }
            rest
        } else {
            middle
        };
        let Some((start, iterations)) = middle.split_first() else {
            return false;
        };
        let outcome = json!({
            "format":"tofu.orchestration.outcome/v1","category":"incomplete",
            "engine_status":"completed","lifecycle_status":"error","chat_status":"done",
            "ok":false,"stop_reason":MAX_ITERATIONS_REASON,"finish_reason":"incomplete","error":""
        });
        finish["outcome"] == outcome
            && start
                == &json!({"type":"loop_start","node_id":self.loop_id,
                "max_iterations":self.iterations,"planner":null})
            && (1..=self.iterations)
                .flat_map(|iteration| {
                    let start = json!({
                        "type":"loop_iteration","node_id":self.loop_id,
                        "iteration":iteration,"max":self.iterations
                    });
                    std::iter::once(start)
                        .chain(self.branch.as_ref().map(PassiveBranch::event))
                        .chain(self.body_fork.as_ref().map(PassiveFork::event))
                })
                .chain(self.exit_fork.as_ref().map(PassiveFork::event))
                .eq(iterations.iter().cloned())
    }
}

pub fn plan(definition: &Map<String, Value>) -> Option<PassiveLoop<'_>> {
    let nodes = definition.get("nodes")?.as_array()?;
    let mut by_id = HashMap::new();
    let (mut start, mut cycle, mut stop, mut branch, mut fork) = (None, None, None, None, None);
    for node in nodes {
        let id = node["id"].as_str().filter(|id| !id.is_empty())?;
        if node["type"] != "control" || by_id.insert(id, node).is_some() {
            return None;
        }
        match node["kind"].as_str()? {
            "start" if start.replace(id).is_none() => {}
            "loop" if cycle.replace(id).is_none() => {}
            "stop" if stop.replace(id).is_none() => {}
            "barrier" => {}
            "parallel" if fork.replace(id).is_none() => {}
            "branch"
                if branch.replace(id).is_none()
                    && (node["params"]["classifier"].is_null()
                        || node["params"]["classifier"] == "") => {}
            _ => return None,
        }
    }
    let (start, cycle, stop) = (start?, cycle?, stop?);
    let params = by_id[cycle].get("params")?.as_object()?;
    if params.get("verifier")?.as_str()? != "none"
        || params
            .get("stop_condition")
            .is_some_and(|value| value != "verdict:STOP")
    {
        return None;
    }
    let iterations = match params.get("max_iterations") {
        None => DEFAULT_MAX_ITERATIONS,
        Some(value) => value.as_i64()?.max(1),
    }
    .min(DEFAULT_EXECUTOR_MAX_ITERATIONS);
    let mut forward: HashMap<_, Vec<_>> = HashMap::new();
    let mut edges = HashSet::new();
    for edge in definition.get("edges")?.as_array()? {
        let (from, to) = (edge["from"].as_str()?, edge["to"].as_str()?);
        if !by_id.contains_key(from)
            || !by_id.contains_key(to)
            || from == to
            || !edges.insert((from, to))
        {
            return None;
        }
        forward.entry(from).or_default().push(to);
    }
    let [first, second] = forward.get(cycle)?.as_slice() else {
        return None;
    };
    if first == second || forward.contains_key(stop) {
        return None;
    }
    let mut visit = HashSet::new();
    let mut walk = |mut id, ends: &[&str], choose_first: bool| {
        let mut path = Vec::new();
        while !ends.contains(&id) {
            if !visit.insert(id) {
                return None;
            }
            path.push(id);
            id = match forward.get(id)?.as_slice() {
                [next] => next,
                [next, ..] if choose_first && branch == Some(id) => next,
                _ => return None,
            };
        }
        Some((id, path))
    };
    let (entry_end, _) = walk(start, &[cycle, fork.unwrap_or(cycle)], false)?;
    let at_entry = entry_end != cycle;
    // A fork inside either successor is only a continuation when its
    // explicit shared barrier leads to one of the original boundaries.
    let fork_region = fork.map(|fork| {
        let returning = fork_region(&by_id, &forward, fork, cycle);
        if at_entry {
            returning.map(|region| (cycle, region))
        } else {
            match (returning, fork_region(&by_id, &forward, fork, stop)) {
                (Some(region), None) => Some((cycle, region)),
                (None, Some(region)) => Some((stop, region)),
                _ => None,
            }
        }
    });
    let fork_region = match fork_region {
        Some(region) => Some(region?),
        None => None,
    };
    let mut ends = vec![cycle, stop];
    if !at_entry {
        ends.extend(fork);
    }
    let (first_end, first_path) = walk(first, &ends, true)?;
    let (second_end, second_path) = walk(second, &ends, true)?;
    let returns = |end| {
        end == cycle
            || (!at_entry
                && Some(end) == fork
                && fork_region
                    .as_ref()
                    .is_some_and(|(target, _)| *target == cycle))
    };
    let (body_id, exit_id, body_path) = match (returns(first_end), returns(second_end)) {
        (true, false) => (*first, *second, first_path),
        (false, true) => (*second, *first, second_path),
        _ => return None,
    };
    let body_has_fork = !at_entry
        && fork_region
            .as_ref()
            .is_some_and(|(target, _)| *target == cycle);
    if body_has_fork && branch.is_some() {
        // A combined branch and fork needs a separate proof of alternative joins.
        return None;
    }
    let branch = if let Some(node_id) = branch {
        let selected = body_path.iter().position(|id| *id == node_id)?;
        let [chosen, alternatives @ ..] = forward.get(node_id)?.as_slice() else {
            return None;
        };
        // Alternatives must join the verified body after the branch or return
        // directly to the loop. Reaching an earlier node would add a cycle.
        let mut joins = body_path[selected + 1..].to_vec();
        joins.push(cycle);
        for alternate in alternatives {
            let (_, path) = walk(alternate, &joins, false)?;
            joins.extend(path);
        }
        Some(PassiveBranch {
            node_id,
            chosen,
            options: 1 + alternatives.len(),
        })
    } else {
        None
    };
    let mut entry_fork = None;
    let mut body_fork = None;
    let mut exit_fork = None;
    if let Some((_, (proof, region))) = fork_region {
        if (!at_entry && Some(first_end) != fork && Some(second_end) != fork)
            || region.iter().any(|id| !visit.insert(*id))
        {
            return None;
        }
        if at_entry {
            entry_fork = Some(proof);
        } else if body_has_fork {
            body_fork = Some(proof);
        } else {
            exit_fork = Some(proof);
        }
    }
    visit.insert(cycle);
    visit.insert(stop);
    if visit.len() != nodes.len() {
        return None;
    }
    Some(PassiveLoop {
        start_id: start,
        loop_id: cycle,
        body_id,
        exit_id,
        stop_id: stop,
        iterations,
        branch,
        entry_fork,
        body_fork,
        exit_fork,
        start: by_id[start],
        node_count: nodes.len(),
    })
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
