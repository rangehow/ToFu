//! Authored topology and journal proof for one bounded, effect-free loop.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::orchestration_parallel_control::start_context;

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
    start: &'a Value,
    node_count: usize,
}

impl PassiveLoop<'_> {
    pub fn verify_completion(
        &self,
        input: &str,
        final_text: &str,
        flow_start: &Value,
        middle: &[Value],
        finish: &Value,
    ) -> bool {
        if final_text != start_context(input, self.start)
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
                .map(|iteration| {
                    json!({
                        "type":"loop_iteration","node_id":self.loop_id,
                        "iteration":iteration,"max":self.iterations
                    })
                })
                .eq(iterations.iter().cloned())
    }
}

pub fn plan(definition: &Map<String, Value>) -> Option<PassiveLoop<'_>> {
    let nodes = definition.get("nodes")?.as_array()?;
    let mut by_id = HashMap::new();
    let (mut start, mut cycle, mut stop) = (None, None, None);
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
    for edge in definition.get("edges")?.as_array()? {
        let (from, to) = (edge["from"].as_str()?, edge["to"].as_str()?);
        if !by_id.contains_key(from) || !by_id.contains_key(to) || from == to {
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
    let mut walk = |mut id, ends: &[&str]| {
        while !ends.contains(&id) {
            if !visit.insert(id) {
                return None;
            }
            let [next] = forward.get(id)?.as_slice() else {
                return None;
            };
            id = next;
        }
        Some(id)
    };
    walk(start, &[cycle])?;
    let first_end = walk(first, &[cycle, stop])?;
    let second_end = walk(second, &[cycle, stop])?;
    let (body_id, exit_id) = match (first_end == cycle, second_end == cycle) {
        (true, false) => (*first, *second),
        (false, true) => (*second, *first),
        _ => return None,
    };
    if visit.len() + 2 != nodes.len() {
        return None;
    }
    Some(PassiveLoop {
        start_id: start,
        loop_id: cycle,
        body_id,
        exit_id,
        stop_id: stop,
        iterations,
        start: by_id[start],
        node_count: nodes.len(),
    })
}
