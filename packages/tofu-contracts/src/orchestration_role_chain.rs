//! Private durable identity shared by orchestration role storage and workers.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const TASK_PREFIX: &str = "orchestration-role-step:";
pub const JOB_KIND: &str = "orchestration-text-role-chain";
pub const FIRST_EDGE_JOB_KIND: &str = "orchestration-first-edge-role-chain";
pub const CHECKLIST_JOB_KIND: &str = "orchestration-checklist-role-chain";
pub const JOB_CONTRACT: &str = "tofu.orchestration-text-role-job/v2";
pub const CHECKLIST_TOOL: &str = "todo_write";

pub fn permits_checklist_tools(tools: &Value) -> bool {
    tools
        .as_array()
        .is_some_and(|tools| tools.len() <= 1 && tools.iter().all(|tool| tool == CHECKLIST_TOOL))
}

fn without_checklist(value: &bool) -> bool {
    !*value
}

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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    branch_picks: BTreeMap<usize, Vec<BranchPick>>,
    #[serde(default, skip_serializing_if = "without_checklist")]
    checklist: bool,
    pub index: usize,
    pub entered: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct BranchPick {
    node_id: String,
    chosen: String,
    options: usize,
}

impl Cursor {
    pub fn new(definition: &Map<String, Value>) -> Option<Self> {
        let cursor = selected_roles(definition, false, false)?;
        (cursor.node_ids.len() > 1).then_some(cursor)
    }

    pub fn first_edge(definition: &Map<String, Value>) -> Option<Self> {
        let cursor = selected_roles(definition, true, false)?;
        (!cursor.node_ids.is_empty() && !cursor.branch_picks.is_empty()).then_some(cursor)
    }

    pub fn with_checklist(definition: &Map<String, Value>) -> Option<Self> {
        let cursor = selected_roles(definition, false, true)?;
        let has_tool = definition["nodes"].as_array()?.iter().any(|node| {
            node["type"] == "role" && node["params"]["tools"] == json!([CHECKLIST_TOOL])
        });
        (!cursor.node_ids.is_empty() && has_tool).then_some(cursor)
    }

    pub fn uses_checklist(&self) -> bool {
        self.checklist
    }

    pub fn job_kind(&self) -> &'static str {
        if self.checklist {
            CHECKLIST_JOB_KIND
        } else if self.branch_picks.is_empty() {
            JOB_KIND
        } else {
            FIRST_EDGE_JOB_KIND
        }
    }

    /// Picks after this many completed roles, before entering any successor.
    pub fn branch_events(&self, after: usize) -> impl Iterator<Item = Value> + '_ {
        self.branch_picks
            .get(&after)
            .into_iter()
            .flatten()
            .map(|pick| {
                json!({
                    "type":"branch_pick","node_id":pick.node_id,"chosen":pick.chosen,
                    "options":pick.options,"how":"first-edge",
                })
            })
    }

    pub fn remaining_branch_count(&self) -> usize {
        self.branch_picks
            .range((
                std::ops::Bound::Excluded(self.index),
                std::ops::Bound::Unbounded,
            ))
            .map(|(_, picks)| picks.len())
            .sum()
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
            && selected_roles(definition, !self.branch_picks.is_empty(), self.checklist)
                .is_some_and(|cursor| {
                    cursor.node_ids == self.node_ids && cursor.branch_picks == self.branch_picks
                })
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
fn selected_roles(
    definition: &Map<String, Value>,
    allow_branch: bool,
    checklist: bool,
) -> Option<Cursor> {
    let nodes = definition.get("nodes")?.as_array()?;
    let edges = definition.get("edges")?.as_array()?;
    if !allow_branch && edges.len() != nodes.len().checked_sub(1)? {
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
    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut origins = HashSet::new();
    let mut distinct_edges = HashSet::new();
    for edge in edges {
        let from = edge["from"].as_str()?;
        let to = edge["to"].as_str()?;
        if !by_id.contains_key(from)
            || !by_id.contains_key(to)
            || !distinct_edges.insert((from, to))
        {
            return None;
        }
        forward.entry(from).or_default().push(to);
        origins.insert(to);
    }
    let mut id = start?;
    if origins.contains(id) {
        return None;
    }
    let mut result = Cursor {
        node_ids: Vec::new(),
        branch_picks: BTreeMap::new(),
        checklist,
        index: 0,
        entered: false,
    };
    let mut seen = HashSet::new();
    for index in 0..nodes.len() {
        if !seen.insert(id) {
            return None;
        }
        let node = by_id.get(id)?;
        let outgoing = forward.get(id).map_or(&[][..], Vec::as_slice);
        let classifier = &node["params"]["classifier"];
        match (node["type"].as_str(), node["kind"].as_str()) {
            (Some("control"), Some("start")) if index == 0 && outgoing.len() == 1 => {}
            (Some("control"), Some("barrier")) if outgoing.len() == 1 => {}
            (Some("role"), _)
                if authorized_role_model(node, checklist).is_some() && outgoing.len() == 1 =>
            {
                result.node_ids.push(id.to_owned());
            }
            (Some("control"), Some("branch"))
                if allow_branch
                    && !outgoing.is_empty()
                    && (outgoing.len() == 1 || classifier.is_null() || classifier == "") =>
            {
                result
                    .branch_picks
                    .entry(result.node_ids.len())
                    .or_default()
                    .push(BranchPick {
                        node_id: id.to_owned(),
                        chosen: outgoing[0].to_owned(),
                        options: outgoing.len(),
                    });
            }
            (Some("control"), Some("stop"))
                if outgoing.is_empty() && (allow_branch || index + 1 == nodes.len()) =>
            {
                return Some(result);
            }
            _ => return None,
        }
        id = outgoing[0];
    }
    None
}

fn node_id(node: &Value) -> Option<&str> {
    node["id"].as_str().filter(|id| !id.is_empty())
}

pub fn authorized_role_model(node: &Value, checklist: bool) -> Option<&str> {
    let tools = &node["params"]["tools"];
    if node["type"] != "role"
        || (if checklist {
            !permits_checklist_tools(tools)
        } else {
            !tools.as_array().is_some_and(Vec::is_empty)
        })
    {
        return None;
    }
    node["params"]["model_override"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

pub fn is_role_tool_projection(kind: &str) -> bool {
    matches!(
        kind,
        "tool_start" | "tool_progress" | "tool_result" | "tool_complete" | "tool_compacted"
    )
}

pub fn step_completion_status(checkpoint_status: &Value) -> Option<&'static str> {
    match checkpoint_status.as_str()? {
        "done" => Some("completed"),
        "aborted" => Some("cancelled"),
        "error" => Some("failed"),
        _ => None,
    }
}
