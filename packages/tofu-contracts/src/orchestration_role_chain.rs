//! Private durable identity shared by orchestration role storage and workers.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const TASK_PREFIX: &str = "orchestration-role-step:";
pub const JOB_KIND: &str = "orchestration-text-role-chain";
pub const JOB_CONTRACT: &str = "tofu.orchestration-text-role-job/v2";

pub fn task_id(run_id: &str, index: usize) -> String {
    format!("{TASK_PREFIX}{run_id}:{index}")
}

pub fn task_identity(task_id: &str) -> Option<(&str, usize)> {
    let (run_id, index) = task_id.strip_prefix(TASK_PREFIX)?.rsplit_once(':')?;
    let parsed_index = index.parse::<usize>().ok()?;
    if run_id.is_empty() || index != parsed_index.to_string() {
        return None;
    }
    Some((run_id, parsed_index))
}

/// The current checkpoint and entry flag are in the run's authoritative state.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Cursor {
    node_ids: Vec<String>,
    pub index: usize,
    pub entered: bool,
}

impl Cursor {
    pub fn new(definition: &Map<String, Value>) -> Option<Self> {
        let node_ids = ordered_roles(definition)?;
        (node_ids.len() > 1).then_some(Self {
            node_ids,
            index: 0,
            entered: false,
        })
    }

    pub fn node_id(&self) -> Option<&str> {
        self.node_ids.get(self.index).map(String::as_str)
    }

    pub fn next_node_id(&self) -> Option<&str> {
        self.node_ids
            .get(self.index.checked_add(1)?)
            .map(String::as_str)
    }

    pub fn remaining_steps(&self) -> usize {
        self.node_ids
            .len()
            .saturating_sub(self.index.saturating_add(1))
    }

    pub fn matches_definition(&self, definition: &Map<String, Value>) -> bool {
        self.node_id().is_some()
            && ordered_roles(definition).is_some_and(|ordered| ordered == self.node_ids)
    }

    pub fn advance(&mut self) -> Option<()> {
        self.next_node_id()?;
        self.index += 1;
        self.entered = false;
        Some(())
    }
}

/// Verify the role order from the saved edges at the storage boundary.
/// The public planner also validates invocation policies and typed inputs.
fn ordered_roles(definition: &Map<String, Value>) -> Option<Vec<String>> {
    let nodes = definition.get("nodes")?.as_array()?;
    let edges = definition.get("edges")?.as_array()?;
    if edges.len() != nodes.len().checked_sub(1)? {
        return None;
    }
    let mut by_id = HashMap::new();
    let mut start = None;
    for node in nodes {
        let id = node_id(node)?;
        if by_id.insert(id, node).is_some() {
            return None;
        }
        if node["type"] == "control" && node["kind"] == "start" && start.replace(id).is_some() {
            return None;
        }
    }
    let mut forward = HashMap::new();
    let mut origins = HashSet::new();
    for edge in edges {
        let from = edge["from"].as_str()?;
        let to = edge["to"].as_str()?;
        if !by_id.contains_key(from)
            || !by_id.contains_key(to)
            || forward.insert(from, to).is_some()
            || !origins.insert(to)
        {
            return None;
        }
    }
    let mut id = start?;
    if origins.contains(id) {
        return None;
    }
    let mut roles = Vec::new();
    for index in 0..nodes.len() {
        let node = by_id.get(id)?;
        match (node["type"].as_str(), node["kind"].as_str()) {
            (Some("control"), Some("start")) if index == 0 => {}
            (Some("control"), Some("barrier")) => {}
            (Some("role"), _) if role_model(node).is_some() => roles.push(id.to_owned()),
            (Some("control"), Some("stop")) if index + 1 == nodes.len() => return Some(roles),
            _ => return None,
        }
        id = forward.get(id)?;
    }
    None
}

fn node_id(node: &Value) -> Option<&str> {
    node["id"].as_str().filter(|id| !id.is_empty())
}

pub fn role_model(node: &Value) -> Option<&str> {
    if node["type"] != "role"
        || !node["params"]["tools"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        return None;
    }
    node["params"]["model_override"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

pub fn step_completion_status(checkpoint_status: &Value) -> Option<&'static str> {
    match checkpoint_status.as_str()? {
        "done" => Some("completed"),
        "aborted" => Some("cancelled"),
        "error" => Some("failed"),
        _ => None,
    }
}
