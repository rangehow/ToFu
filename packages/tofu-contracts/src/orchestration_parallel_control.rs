//! Shared proof of one deterministic fork/join with passive control branches.
//!
//! The execution planner and durable completion authorities use the same
//! authored topology, start context, merge semantics, and replay event.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

pub struct ParallelControl<'a> {
    pub start_id: &'a str,
    pub fork: PassiveFork<'a>,
    start: &'a Value,
}

impl ParallelControl<'_> {
    pub fn event(&self) -> Value {
        self.fork.event()
    }

    pub fn final_context(&self, input: &str) -> String {
        self.fork.merge_context(start_context(input, self.start))
    }

    pub fn matches_final(&self, input: &str, stored: &str) -> bool {
        self.fork
            .matches_context(start_context(input, self.start), stored)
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
        if context.is_empty() {
            return stored.is_empty();
        }
        let Some(copies) = self.repeated_copies(iterations) else {
            return false;
        };
        merged_parts(context, std::iter::repeat_n(context, copies - 1))
            .try_fold(stored, |rest, part| rest.strip_prefix(part))
            == Some("")
    }

    pub fn matches_context(&self, context: &str, stored: &str) -> bool {
        merged_parts(context, std::iter::repeat_n(context, self.branches.len()))
            .try_fold(stored, |rest, part| rest.strip_prefix(part))
            == Some("")
    }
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
    let (mut start, mut fork, mut stop) = (None, None, None);
    for node in definition.get("nodes")?.as_array()? {
        let id = node["id"].as_str().filter(|id| !id.is_empty())?;
        if node["type"] != "control" || by_id.insert(id, node).is_some() {
            return None;
        }
        match node["kind"].as_str()? {
            "start" if start.replace(id).is_none() => {}
            "parallel" if fork.replace(id).is_none() => {}
            "stop" if stop.replace(id).is_none() => {}
            "barrier" => {}
            _ => return None,
        }
    }
    let (start, fork, stop) = (start?, fork?, stop?);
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
    let prefix = linear_path(&forward, start, fork)?;
    let (fork, mut visited) = fork_region(&by_id, &forward, fork, stop)?;
    for id in prefix.into_iter().take_while(|id| *id != fork.fork_id) {
        if !visited.insert(id) {
            return None;
        }
    }
    if visited.len() != by_id.len() {
        return None;
    }
    Some(ParallelControl {
        start_id: start,
        fork,
        start: by_id[start],
    })
}

fn linear_path<'a>(
    forward: &HashMap<&'a str, Vec<&'a str>>,
    mut id: &'a str,
    target: &str,
) -> Option<Vec<&'a str>> {
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    while seen.insert(id) {
        path.push(id);
        if id == target {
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
        .map(|entry| linear_path(forward, entry, end))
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
    for id in linear_path(forward, join, end)? {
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
