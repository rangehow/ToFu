//! Private durable identity shared by orchestration role storage and workers.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const TASK_PREFIX: &str = "orchestration-role-step:";
pub const JOB_KIND: &str = "orchestration-text-role-chain";
pub const FIRST_EDGE_JOB_KIND: &str = "orchestration-first-edge-role-chain";
pub const CHECKLIST_JOB_KIND: &str = "orchestration-checklist-role-chain";
pub const FIRST_EDGE_CHECKLIST_JOB_KIND: &str = "orchestration-first-edge-checklist-role-chain";
pub const JOB_CONTRACT: &str = "tofu.orchestration-text-role-job/v2";
pub const CHECKLIST_TOOL: &str = "todo_write";

pub fn is_role_chain_job_kind(kind: &str) -> bool {
    kind == JOB_KIND || is_first_edge_job_kind(kind) || is_checklist_job_kind(kind)
}

pub fn is_first_edge_job_kind(kind: &str) -> bool {
    matches!(kind, FIRST_EDGE_JOB_KIND | FIRST_EDGE_CHECKLIST_JOB_KIND)
}

pub fn is_checklist_job_kind(kind: &str) -> bool {
    matches!(kind, CHECKLIST_JOB_KIND | FIRST_EDGE_CHECKLIST_JOB_KIND)
}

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

pub fn first_edge_branch_event(node_id: &str, chosen: &str, options: usize) -> Value {
    json!({
        "type":"branch_pick","node_id":node_id,"chosen":chosen,
        "options":options,"how":"first-edge",
    })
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
        selected_roles(definition, false, true)
    }

    pub fn first_edge_with_checklist(definition: &Map<String, Value>) -> Option<Self> {
        let cursor = selected_roles(definition, true, true)?;
        (!cursor.branch_picks.is_empty()).then_some(cursor)
    }

    pub fn uses_checklist(&self) -> bool {
        self.checklist
    }

    pub fn job_kind(&self) -> &'static str {
        match (self.checklist, self.branch_picks.is_empty()) {
            (false, true) => JOB_KIND,
            (false, false) => FIRST_EDGE_JOB_KIND,
            (true, true) => CHECKLIST_JOB_KIND,
            (true, false) => FIRST_EDGE_CHECKLIST_JOB_KIND,
        }
    }

    /// Picks after this many completed roles, before entering any successor.
    pub fn branch_events(&self, after: usize) -> impl Iterator<Item = Value> + '_ {
        self.branch_picks
            .get(&after)
            .into_iter()
            .flatten()
            .map(|pick| first_edge_branch_event(&pick.node_id, &pick.chosen, pick.options))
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

pub struct CompletedControl<'a> {
    pub events: &'a [Value],
    pub status: &'static str,
    pub error: Option<&'static str>,
}

/// Verify a terminal control journal and derive the stored outcome.
pub fn completed_control_events<'a>(
    definition: &Map<String, Value>,
    input: &str,
    final_text: &str,
    events: &'a Value,
) -> Option<CompletedControl<'a>> {
    let events = events.as_array()?.as_slice();
    let [journal_start, journal_ready, start, middle @ .., finish] = events else {
        return None;
    };
    if journal_start["type"] != "execution_journal_start"
        || journal_ready["type"] != "execution_journal_ready"
        || start["type"] != "flow_start"
        || finish["type"] != "flow_complete"
    {
        return None;
    }
    let success = (finish["lifecycle_status"] == "done" && finish["ok"] == true).then_some(
        CompletedControl {
            events,
            status: "done",
            error: None,
        },
    );
    let Some(nodes) = definition.get("nodes").and_then(Value::as_array) else {
        return middle.is_empty().then_some(()).and(success);
    };
    let has_subflow = nodes.iter().any(|node| node["type"] == "subflow");
    let expanded;
    let definition = if has_subflow {
        expanded = crate::orchestration_subflow::expand_subflows(
            &Value::Object(definition.clone()),
            &Map::new(),
            0,
            &|_| {},
        )
        .ok()?;
        expanded.as_object()?
    } else {
        definition
    };
    let nodes = definition.get("nodes")?.as_array()?;
    if nodes.iter().any(|node| node["type"] == "subflow") {
        return None;
    }
    let loop_opening = match middle {
        [first, next, ..] if first["type"] == "parallel_start" => next["type"] == "loop_start",
        [first, ..] => first["type"] == "loop_start",
        [] => false,
    };
    if loop_opening {
        use crate::orchestration_passive_loop::{plan, MAX_ITERATIONS_REASON};
        if has_subflow || start.get("name") != definition.get("name") {
            return None;
        }
        let proof = plan(definition)?;
        return proof
            .verify_completion(input, final_text, start, middle, finish)
            .then_some(CompletedControl {
                events,
                status: "error",
                error: Some(MAX_ITERATIONS_REASON),
            });
    }
    if nodes.iter().any(|node| node["kind"] == "parallel") {
        if has_subflow {
            return None;
        }
        let plan = crate::orchestration_parallel_control::plan(definition)?;
        return (plan.events().eq(middle.iter().cloned())
            && start["nodes"] == nodes.len()
            && start.get("name") == definition.get("name")
            && finish["agents_run"] == 0
            && plan.matches_final(input, final_text))
        .then_some(())
        .and(success);
    }
    if middle.is_empty()
        && !nodes
            .iter()
            .any(|node| matches!(node["kind"].as_str(), Some("branch" | "loop")))
    {
        return success;
    }
    let cursor = selected_roles(definition, true, false)?;
    if !cursor.node_ids.is_empty()
        || cursor.branch_picks.is_empty()
        || !cursor.branch_events(0).eq(middle.iter().cloned())
        || finish["agents_run"] != 0
    {
        return None;
    }
    success
}

/// Verify the role order from the saved edges at the storage boundary.
/// The public planner also validates invocation policies and typed inputs.
fn selected_roles(
    definition: &Map<String, Value>,
    allow_branch: bool,
    checklist: bool,
) -> Option<Cursor> {
    selected_path(definition, allow_branch, checklist, false)
}

/// Reconstruct the only human effect and its surrounding branch picks from
/// the same saved edge order used by role admission.
pub(crate) fn human_gate_branch_path(
    definition: &Map<String, Value>,
    node_id: &str,
) -> Option<[Vec<Value>; 2]> {
    let nodes = definition.get("nodes")?.as_array()?;
    if nodes.iter().any(|node| node["type"] == "subflow") {
        return None;
    }
    let cursor = selected_path(definition, true, false, true)?;
    if cursor.node_ids.as_slice() != [node_id] || cursor.branch_picks.is_empty() {
        return None;
    }
    Some([
        cursor.branch_events(0).collect(),
        cursor.branch_events(1).collect(),
    ])
}

fn selected_path(
    definition: &Map<String, Value>,
    allow_branch: bool,
    checklist: bool,
    human_gate: bool,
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
    let mut has_checklist_tool = false;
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
                if !human_gate
                    && authorized_role_model(node, checklist).is_some()
                    && outgoing.len() == 1 =>
            {
                result.node_ids.push(id.to_owned());
                has_checklist_tool |= node["params"]["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty());
            }
            (Some("control"), Some("human"))
                if human_gate && result.node_ids.is_empty() && outgoing.len() == 1 =>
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
                return (!checklist || has_checklist_tool).then_some(result);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_edge_checklist_grant_only_uses_roles_on_the_selected_path() {
        let mut definition = json!({
            "nodes":[
                {"id":"start","type":"control","kind":"start"},
                {"id":"branch","type":"control","kind":"branch"},
                {"id":"checklist","type":"role","params":{"tools":["todo_write"],"model_override":"gpt-4.1"}},
                {"id":"plain","type":"role","params":{"tools":[],"model_override":"gpt-4.1"}},
                {"id":"stop","type":"control","kind":"stop"}
            ],
            "edges":[{"from":"start","to":"branch"},{"from":"branch","to":"checklist"},
                {"from":"branch","to":"plain"},{"from":"checklist","to":"stop"},{"from":"plain","to":"stop"}]
        });
        let cursor = Cursor::first_edge_with_checklist(definition.as_object().unwrap()).unwrap();
        assert_eq!(cursor.job_kind(), FIRST_EDGE_CHECKLIST_JOB_KIND);
        assert_eq!(cursor.node_id(), Some("checklist"));
        assert_eq!(cursor.branch_events(0).count(), 1);
        let restored: Cursor = serde_json::from_value(json!(cursor)).unwrap();
        assert!(restored.matches_definition(definition.as_object().unwrap()));

        definition["edges"].as_array_mut().unwrap().swap(1, 2);
        assert!(Cursor::first_edge_with_checklist(definition.as_object().unwrap()).is_none());
        assert!(!restored.matches_definition(definition.as_object().unwrap()));
        let plain = Cursor::first_edge(definition.as_object().unwrap()).unwrap();
        assert_eq!(plain.job_kind(), FIRST_EDGE_JOB_KIND);
        assert_eq!(plain.node_id(), Some("plain"));
    }
}
