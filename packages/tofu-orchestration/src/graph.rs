//! Pure graph topology queries (`GraphNavigator`), Sugiyama/BFS canvas layout,
//! inline-subflow macro expansion, and dry-run plan compilation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::specs::{
    py_repr, py_str_repr, resolve_node_runtime_param, MAX_SUBFLOW_DEPTH, SCHEMA_ID,
};

// ── GraphNavigator ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct GraphNavigator {
    pub nodes: Map<String, Value>,
    pub fwd: Map<String, Value>,
    pub rev: Map<String, Value>,
}

impl GraphNavigator {
    pub fn from_adjacency(
        nodes: Map<String, Value>,
        fwd: Map<String, Value>,
        rev: Map<String, Value>,
    ) -> Self {
        Self { nodes, fwd, rev }
    }

    pub fn from_edges(nodes: Map<String, Value>, edges: &[Value]) -> Self {
        let mut fwd_lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut rev_lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for node_id in nodes.keys() {
            fwd_lists.insert(node_id.clone(), Vec::new());
            rev_lists.insert(node_id.clone(), Vec::new());
        }
        for edge in edges {
            let Some(edge_obj) = edge.as_object() else {
                continue;
            };
            let Some(source) = edge_obj.get("from").and_then(Value::as_str) else {
                continue;
            };
            let Some(target) = edge_obj.get("to").and_then(Value::as_str) else {
                continue;
            };
            if nodes.contains_key(source) && nodes.contains_key(target) {
                fwd_lists
                    .entry(source.to_string())
                    .or_default()
                    .push(target.to_string());
                rev_lists
                    .entry(target.to_string())
                    .or_default()
                    .push(source.to_string());
            }
        }
        let mut fwd = Map::new();
        let mut rev = Map::new();
        for node_id in nodes.keys() {
            fwd.insert(
                node_id.clone(),
                json!(fwd_lists.get(node_id).cloned().unwrap_or_default()),
            );
            rev.insert(
                node_id.clone(),
                json!(rev_lists.get(node_id).cloned().unwrap_or_default()),
            );
        }
        Self { nodes, fwd, rev }
    }

    fn fwd_of(&self, node_id: &str) -> Vec<&str> {
        self.fwd
            .get(node_id)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    fn rev_of(&self, node_id: &str) -> Vec<&str> {
        self.rev
            .get(node_id)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    pub fn node_label(&self, node_id: &str) -> String {
        if let Some(node) = self.nodes.get(node_id).and_then(Value::as_object) {
            for field in ["name", "role", "kind"] {
                if let Some(s) = node.get(field).and_then(Value::as_str) {
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
        }
        node_id.to_string()
    }

    pub fn single_next(&self, node_id: &str) -> Option<String> {
        self.fwd_of(node_id).first().map(|s| (*s).to_string())
    }

    pub fn find_start(&self) -> Result<String, String> {
        for (node_id, node) in &self.nodes {
            if node
                .as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("start")
            {
                return Ok(node_id.clone());
            }
        }
        for node_id in self.nodes.keys() {
            if self.rev_of(node_id).is_empty() {
                return Ok(node_id.clone());
            }
        }
        Err("no start node and no source node".to_string())
    }

    pub fn reachable(&self, start: &str) -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = vec![start.to_string()];
        while let Some(node_id) = stack.pop() {
            if !seen.insert(node_id.clone()) {
                continue;
            }
            for succ in self.fwd_of(&node_id) {
                stack.push(succ.to_string());
            }
        }
        seen
    }

    pub fn can_reach(&self, start: &str, target: &str, avoid: &str) -> bool {
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack: Vec<String> = vec![start.to_string()];
        while let Some(node_id) = stack.pop() {
            if node_id == target {
                return true;
            }
            if seen.contains(&node_id)
                || (!avoid.is_empty() && node_id == avoid && node_id != start)
            {
                continue;
            }
            seen.insert(node_id.clone());
            for succ in self.fwd_of(&node_id) {
                if succ == target {
                    return true;
                }
                if avoid.is_empty() || succ != avoid {
                    stack.push(succ.to_string());
                }
            }
        }
        false
    }

    pub fn distance(&self, start: &str, target: &str) -> i64 {
        let mut queue: VecDeque<(String, i64)> = VecDeque::new();
        let mut seen: HashSet<String> = HashSet::new();
        queue.push_back((start.to_string(), 0));
        seen.insert(start.to_string());
        while let Some((node_id, dist)) = queue.pop_front() {
            if node_id == target {
                return dist;
            }
            for succ in self.fwd_of(&node_id) {
                if seen.insert(succ.to_string()) {
                    queue.push_back((succ.to_string(), dist + 1));
                }
            }
        }
        1 << 30
    }

    pub fn loop_parts(&self, loop_id: &str) -> (Option<String>, Option<String>) {
        let successors: Vec<String> = self
            .fwd_of(loop_id)
            .into_iter()
            .map(ToString::to_string)
            .collect();
        let mut body: Option<String> = None;
        let mut exit_node: Option<String> = None;
        for succ in &successors {
            if self.can_reach(succ, loop_id, loop_id) {
                if body.is_none() {
                    body = Some(succ.clone());
                }
            } else if exit_node.is_none() {
                exit_node = Some(succ.clone());
            }
        }
        if body.is_none() {
            body = successors.first().cloned();
        }
        if exit_node.is_none() {
            exit_node = successors
                .iter()
                .find(|s| Some(*s) != body.as_ref())
                .cloned();
        }
        (body, exit_node)
    }

    pub fn find_loop_planner(&self, loop_id: &str, body_entry: Option<&str>) -> Option<String> {
        for pred in self.rev_of(loop_id) {
            let is_role = self
                .nodes
                .get(pred)
                .and_then(Value::as_object)
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("role");
            if !is_role {
                continue;
            }
            if let Some(entry) = body_entry {
                if !entry.is_empty() && self.can_reach(entry, pred, loop_id) {
                    continue;
                }
            }
            return Some(pred.to_string());
        }
        None
    }

    pub fn find_common_barrier(&self, branches: &[String]) -> Option<String> {
        if branches.is_empty() {
            return None;
        }
        let mut iter = branches.iter().map(|b| self.reachable(b));
        let mut common = iter.next().unwrap_or_default();
        for set in iter {
            common = common.intersection(&set).cloned().collect();
        }
        let barriers: Vec<String> = common
            .iter()
            .filter(|id| {
                self.nodes
                    .get(*id)
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    == Some("barrier")
            })
            .cloned()
            .collect();
        let candidates: Vec<String> = if !barriers.is_empty() {
            barriers
        } else {
            common.into_iter().collect()
        };
        if candidates.is_empty() {
            return None;
        }
        let order: HashMap<&str, usize> = self
            .nodes
            .keys()
            .enumerate()
            .map(|(idx, k)| (k.as_str(), idx))
            .collect();
        let first_branch = &branches[0];
        candidates.into_iter().min_by_key(|node_id| {
            (
                self.distance(first_branch, node_id),
                *order.get(node_id.as_str()).unwrap_or(&usize::MAX),
            )
        })
    }
}

// ── Canvas layout (_layout.py) ──────────────────────────────────────────

fn is_finite_coord(val: Option<&Value>) -> bool {
    let Some(v) = val else {
        return false;
    };
    if v.is_boolean() {
        return false;
    }
    match v.as_f64() {
        Some(f) => f.is_finite(),
        None => false,
    }
}

pub fn has_definition_layout(defn: &Value) -> bool {
    let Some(nodes) = defn
        .as_object()
        .and_then(|o| o.get("nodes"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    nodes.iter().all(|node| {
        node.as_object()
            .and_then(|o| o.get("pos"))
            .and_then(Value::as_object)
            .is_some_and(|pos| is_finite_coord(pos.get("x")) && is_finite_coord(pos.get("y")))
    })
}

pub fn layout_definition_in_place(defn: &mut Value, x_gap: i64, y_gap: i64, x0: i64, y0: i64) {
    let Some(obj) = defn.as_object_mut() else {
        return;
    };
    let nodes_snapshot: Vec<Value> = match obj.get("nodes").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.clone(),
        _ => return,
    };
    let edges_snapshot: Vec<Value> = obj
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let ids: Vec<String> = nodes_snapshot
        .iter()
        .filter_map(|n| n.as_object())
        .filter_map(|o| o.get("id").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut indeg: HashMap<&str, usize> = ids.iter().map(|id| (id.as_str(), 0)).collect();
    let mut adj: HashMap<&str, Vec<&str>> =
        ids.iter().map(|id| (id.as_str(), Vec::new())).collect();

    for e in &edges_snapshot {
        let Some(eo) = e.as_object() else {
            continue;
        };
        let (Some(s), Some(d)) = (
            eo.get("from").and_then(Value::as_str),
            eo.get("to").and_then(Value::as_str),
        ) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) {
            adj.entry(s).or_default().push(d);
            *indeg.entry(d).or_insert(0) += 1;
        }
    }

    let mut seeds: Vec<&str> = Vec::new();
    for n in &nodes_snapshot {
        let Some(no) = n.as_object() else {
            continue;
        };
        let Some(nid) = no
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let is_start = no.get("kind").and_then(Value::as_str) == Some("start");
        let is_source = indeg.get(nid).copied().unwrap_or(0) == 0;
        if is_start || is_source {
            seeds.push(nid);
        }
    }
    if seeds.is_empty() && !ids.is_empty() {
        seeds.push(ids[0].as_str());
    }

    let mut layer: HashMap<&str, usize> = HashMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for sid in seeds {
        layer.insert(sid, 0);
        queue.push_back(sid);
    }
    while let Some(u) = queue.pop_front() {
        let u_layer = layer[u];
        if let Some(neighbors) = adj.get(u) {
            for &v in neighbors {
                if !layer.contains_key(v) {
                    layer.insert(v, u_layer + 1);
                    queue.push_back(v);
                }
            }
        }
    }

    let max_layer = layer.values().copied().max().unwrap_or(0);
    for id in &ids {
        layer.entry(id.as_str()).or_insert(max_layer + 1);
    }

    let mut by_layer: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for id in &ids {
        let lyr = layer[id.as_str()];
        by_layer.entry(lyr).or_default().push(id.as_str());
    }

    let mut undirected: HashMap<&str, Vec<&str>> =
        ids.iter().map(|id| (id.as_str(), Vec::new())).collect();
    for e in &edges_snapshot {
        let Some(eo) = e.as_object() else {
            continue;
        };
        let (Some(s), Some(d)) = (
            eo.get("from").and_then(Value::as_str),
            eo.get("to").and_then(Value::as_str),
        ) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) && s != d {
            undirected.entry(s).or_default().push(d);
            undirected.entry(d).or_default().push(s);
        }
    }

    let mut order: HashMap<&str, usize> = HashMap::new();
    for members in by_layer.values() {
        for (i, &nid) in members.iter().enumerate() {
            order.insert(nid, i);
        }
    }

    let layers_sorted: Vec<usize> = by_layer.keys().copied().collect();
    for sweep in 0..4 {
        let going_down = sweep % 2 == 0;
        let seq: Vec<usize> = if going_down {
            layers_sorted.clone()
        } else {
            layers_sorted.iter().rev().copied().collect()
        };
        for lyr in seq {
            let adj_lyr: Option<usize> = if going_down {
                lyr.checked_sub(1)
            } else {
                Some(lyr + 1)
            };
            let members = by_layer.get(&lyr).cloned().unwrap_or_default();
            let mut keyed: Vec<(f64, usize, &str)> = Vec::with_capacity(members.len());
            for nid in members {
                let mut refs: Vec<usize> = Vec::new();
                if let Some(target_lyr) = adj_lyr {
                    if let Some(nbrs) = undirected.get(nid) {
                        for &v in nbrs {
                            if layer.get(v).copied() == Some(target_lyr) {
                                refs.push(order[v]);
                            }
                        }
                    }
                }
                let bary = if refs.is_empty() {
                    order[nid] as f64
                } else {
                    refs.iter().sum::<usize>() as f64 / refs.len() as f64
                };
                keyed.push((bary, order[nid], nid));
            }
            keyed.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(b.2))
            });
            let new_members: Vec<&str> = keyed.into_iter().map(|(_, _, nid)| nid).collect();
            for (i, &nid) in new_members.iter().enumerate() {
                order.insert(nid, i);
            }
            by_layer.insert(lyr, new_members);
        }
    }

    let widest = by_layer.values().map(Vec::len).max().unwrap_or(1) as i64;
    let mut positions: HashMap<String, Value> = HashMap::new();
    for lyr in &layers_sorted {
        let members = &by_layer[lyr];
        let offset = (widest - members.len() as i64) * x_gap / 2;
        for (i, &nid) in members.iter().enumerate() {
            positions.insert(
                nid.to_string(),
                json!({
                    "x": x0 + offset + (i as i64) * x_gap,
                    "y": y0 + (*lyr as i64) * y_gap,
                }),
            );
        }
    }

    if let Some(nodes_mut) = obj.get_mut("nodes").and_then(Value::as_array_mut) {
        // Match Python's `id_to_node = {n.get('id'): n ...}`: last node with a given id gets pos.
        let mut last_idx_by_id: HashMap<String, usize> = HashMap::new();
        for (idx, n) in nodes_mut.iter().enumerate() {
            if let Some(nid) = n
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
            {
                last_idx_by_id.insert(nid.to_string(), idx);
            }
        }
        for (nid, pos) in positions {
            if let Some(&idx) = last_idx_by_id.get(&nid) {
                if let Some(no) = nodes_mut[idx].as_object_mut() {
                    no.insert("pos".into(), pos);
                }
            }
        }
    }
}

pub fn project_definition_layout(defn: &Value) -> Value {
    let mut projected = defn.clone();
    if !has_definition_layout(&projected) {
        layout_definition_in_place(&mut projected, 230, 150, 40, 30);
    }
    projected
}

// ── Inline-subflow macro expansion (_subflow_expansion.py) ──────────────

pub fn expand_subflows(
    definition: &Value,
    resolved_refs: &Map<String, Value>,
    depth: usize,
) -> Result<Value, String> {
    if depth > MAX_SUBFLOW_DEPTH {
        return Err(format!(
            "subflow nesting exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})"
        ));
    }
    let nodes = definition
        .as_object()
        .and_then(|o| o.get("nodes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let edges = definition
        .as_object()
        .and_then(|o| o.get("edges"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let has_inline = nodes.iter().any(|node| {
        node.as_object().is_some_and(|o| {
            o.get("type").and_then(Value::as_str) == Some("subflow")
                && resolve_node_runtime_param(node, "scope").as_str() == Some("inline")
        })
    });
    if !has_inline {
        return Ok(definition.clone());
    }

    let mut out_nodes: Vec<Value> = Vec::new();
    let mut out_edges: Vec<Value> = edges.into_iter().filter(Value::is_object).collect();

    for node in nodes {
        let is_subflow = node
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("subflow");
        if !is_subflow {
            out_nodes.push(node);
            continue;
        }
        if resolve_node_runtime_param(&node, "scope").as_str() == Some("isolated") {
            out_nodes.push(node);
            continue;
        }
        let subflow_id_val = node.get("id").cloned().unwrap_or(Value::Null);
        let subflow_id = subflow_id_val.as_str().unwrap_or("").to_string();
        let params = node
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let child_raw = match params.get("definition") {
            Some(c) if !c.is_null() => c.clone(),
            _ => {
                let ref_val = params.get("ref").cloned().unwrap_or(Value::Null);
                let ref_str = ref_val.as_str().filter(|s| !s.is_empty());
                match ref_str.and_then(|r| resolved_refs.get(r)) {
                    Some(resolved) if resolved.is_object() => resolved.clone(),
                    Some(_) => {
                        return Err(format!(
                            "subflow {} ref {} did not resolve to a definition",
                            py_repr(&subflow_id_val),
                            py_repr(&ref_val),
                        ));
                    }
                    None => {
                        return Err(format!(
                            "subflow {} has a ref {} but no resolver was supplied to expand it",
                            py_repr(&subflow_id_val),
                            py_repr(&ref_val),
                        ));
                    }
                }
            }
        };

        let child = expand_subflows(&child_raw, resolved_refs, depth + 1)?;
        let child_nodes: Vec<Value> = child
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .collect();
        let child_edges: Vec<Value> = child
            .get("edges")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(Value::is_object)
            .collect();

        let prefix = format!("{subflow_id}/");
        let prefixed = |cid: &str| format!("{prefix}{cid}");

        let child_starts: HashSet<String> = child_nodes
            .iter()
            .filter(|c| c.get("kind").and_then(Value::as_str) == Some("start"))
            .filter_map(|c| c.get("id").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();
        let child_stops: HashSet<String> = child_nodes
            .iter()
            .filter(|c| c.get("kind").and_then(Value::as_str) == Some("stop"))
            .filter_map(|c| c.get("id").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();

        let mut entries: Vec<String> = child_edges
            .iter()
            .filter(|e| {
                e.get("from")
                    .and_then(Value::as_str)
                    .is_some_and(|s| child_starts.contains(s))
            })
            .filter_map(|e| e.get("to").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();
        let exits: Vec<String> = child_edges
            .iter()
            .filter(|e| {
                e.get("to")
                    .and_then(Value::as_str)
                    .is_some_and(|s| child_stops.contains(s))
            })
            .filter_map(|e| e.get("from").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();

        // A start-to-stop child has no interior node. Retain its start as a
        // barrier so the surrounding graph can splice through the child.
        if child_nodes.len() == 2
            && child_edges.len() == 1
            && entries.first().is_some_and(|id| child_stops.contains(id))
            && exits.first().is_some_and(|id| child_starts.contains(id))
        {
            let passthrough = &exits[0];
            out_nodes.push(json!({"id": prefixed(passthrough), "type": "control", "kind": "barrier"}));
            entries[0] = passthrough.clone();
        }

        for child_node in &child_nodes {
            let cid = child_node.get("id").and_then(Value::as_str).unwrap_or("");
            if child_starts.contains(cid) || child_stops.contains(cid) {
                continue;
            }
            let mut spliced = child_node.clone();
            if let Some(so) = spliced.as_object_mut() {
                so.insert("id".into(), json!(prefixed(cid)));
            }
            out_nodes.push(spliced);
        }

        for child_edge in &child_edges {
            let source = child_edge.get("from").and_then(Value::as_str).unwrap_or("");
            let target = child_edge.get("to").and_then(Value::as_str).unwrap_or("");
            if child_starts.contains(source)
                || child_stops.contains(target)
                || child_stops.contains(source)
                || child_starts.contains(target)
            {
                continue;
            }
            out_edges.push(json!({
                "from": prefixed(source),
                "to": prefixed(target),
            }));
        }

        let mut rewired: Vec<Value> = Vec::new();
        for edge in out_edges {
            let from_s = edge.get("from").and_then(Value::as_str);
            let to_s = edge.get("to").and_then(Value::as_str);
            if to_s == Some(subflow_id.as_str()) {
                for entry in &entries {
                    rewired.push(json!({
                        "from": edge.get("from").cloned().unwrap_or(Value::Null),
                        "to": prefixed(entry),
                    }));
                }
            } else if from_s == Some(subflow_id.as_str()) {
                for exit_id in &exits {
                    rewired.push(json!({
                        "from": prefixed(exit_id),
                        "to": edge.get("to").cloned().unwrap_or(Value::Null),
                    }));
                }
            } else {
                rewired.push(edge);
            }
        }
        out_edges = rewired;
    }

    let schema = definition
        .get("schema")
        .cloned()
        .unwrap_or_else(|| json!(SCHEMA_ID));
    let name = definition.get("name").cloned().unwrap_or_else(|| json!(""));
    let mut result = json!({
        "schema": schema,
        "name": name,
        "nodes": out_nodes,
        "edges": out_edges,
    });
    layout_definition_in_place(&mut result, 230, 150, 40, 30);
    Ok(result)
}

// ── Dry-run plan compiler (plan.py) ─────────────────────────────────────

pub fn compile_plan(definition: &Value) -> Value {
    let verdict = crate::validation::validate_definition(definition, 0, &BTreeSet::new());
    if verdict.get("ok").and_then(Value::as_bool) != Some(true) {
        let err_str = verdict
            .get("errors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        return json!({
            "ok": false,
            "steps": [],
            "error": err_str,
        });
    }

    let expanded = match expand_subflows(definition, &Map::new(), 0) {
        Ok(d) => d,
        Err(err) => {
            return json!({
                "ok": false,
                "steps": [],
                "error": format!("subflow: {err}"),
            });
        }
    };

    let mut nodes_map = Map::new();
    if let Some(nodes) = expanded.get("nodes").and_then(Value::as_array) {
        for node in nodes {
            if let Some(id) = node.get("id").and_then(Value::as_str) {
                nodes_map.insert(id.to_string(), node.clone());
            }
        }
    }
    let edges = expanded
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let navigator = GraphNavigator::from_edges(nodes_map.clone(), &edges);
    let mut current = match navigator.find_start() {
        Ok(start) => Some(start),
        Err(e) => {
            return json!({
                "ok": false,
                "steps": [],
                "error": e,
            });
        }
    };

    let mut steps: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut guard: usize = 0;
    let limit = nodes_map.len() * 3;

    while let Some(cur) = current.clone() {
        if guard >= limit {
            break;
        }
        guard += 1;
        if seen.contains(&cur) {
            steps.push(json!({"node_id": cur, "action": "loop-back"}));
            break;
        }
        seen.insert(cur.clone());
        let Some(node) = nodes_map.get(&cur) else {
            break;
        };
        let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
        let kind = node.get("kind").and_then(Value::as_str);
        if node_type == "role" {
            steps.push(json!({
                "node_id": cur,
                "role": node.get("role").cloned().unwrap_or(Value::Null),
                "action": "run-agent",
            }));
        } else if node_type == "subflow" {
            steps.push(json!({
                "node_id": cur,
                "role": node.get("role").cloned().unwrap_or(Value::Null),
                "action": "run-subflow",
                "scope": resolve_node_runtime_param(node, "scope"),
            }));
        } else if kind == Some("artifact") {
            steps.push(json!({
                "node_id": cur,
                "kind": "artifact",
                "action": "declare-deliverable",
                "path": resolve_node_runtime_param(node, "path"),
            }));
        } else if kind == Some("human") {
            let mode = resolve_node_runtime_param(node, "mode");
            let mode_str = mode.as_str().unwrap_or("");
            steps.push(json!({
                "node_id": cur,
                "kind": "human",
                "action": format!("human-{mode_str}"),
            }));
        } else {
            let kind_val = node.get("kind").cloned().unwrap_or(Value::Null);
            steps.push(json!({
                "node_id": cur,
                "kind": kind_val.clone(),
                "action": kind_val,
            }));
        }
        if kind == Some("stop") {
            break;
        }
        current = navigator.single_next(&cur);
    }

    json!({
        "ok": true,
        "steps": steps,
        "error": Value::Null,
    })
}

// ── Dynamic fanout expansion validation & DAG check (fanout_runtime.py) ──

pub fn validate_fanout_expansion_specs(text: &str) -> Result<Value, String> {
    if text.len() > 64 * 1024 {
        return Err("fanout expansion exceeds 64 KiB".to_string());
    }
    let rows_val: Value =
        serde_json::from_str(text).map_err(|_| "fanout requires a JSON task array".to_string())?;
    let Some(rows) = rows_val.as_array() else {
        return Err("fanout requires a nonempty task array".to_string());
    };
    if rows.is_empty() {
        return Err("fanout requires a nonempty task array".to_string());
    }

    const ALLOWED_KEYS: &[&str] = &[
        "id",
        "role",
        "objective",
        "context",
        "depends_on",
        "model_override",
        "tools",
    ];

    let mut specs: Vec<Value> = Vec::with_capacity(rows.len());
    let mut ids_set: BTreeSet<String> = BTreeSet::new();
    let mut objectives_set: BTreeSet<String> = BTreeSet::new();
    let mut deps_by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for row in rows {
        let Some(obj) = row.as_object() else {
            return Err("invalid fanout task fields".to_string());
        };
        if obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str())) {
            return Err("invalid fanout task fields".to_string());
        }
        let Some(identity) = obj.get("id").and_then(Value::as_str) else {
            return Err("fanout task requires a bounded id".to_string());
        };
        if identity.trim().is_empty() || identity.chars().count() > 128 {
            return Err("fanout task requires a bounded id".to_string());
        }

        let role = match obj.get("role") {
            None => "general",
            Some(v) => match v.as_str() {
                Some(s) if !s.is_empty() && s.chars().count() <= 128 => s,
                _ => {
                    return Err("invalid fanout task identity, context or dependencies".to_string())
                }
            },
        };
        let objective = match obj.get("objective").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s,
            _ => return Err("invalid fanout task identity, context or dependencies".to_string()),
        };
        let context = match obj.get("context") {
            None => "",
            Some(v) => match v.as_str() {
                Some(s) if s.chars().count() <= 4000 => s,
                _ => {
                    return Err("invalid fanout task identity, context or dependencies".to_string())
                }
            },
        };
        let deps: Vec<String> = match obj.get("depends_on") {
            None => Vec::new(),
            Some(v) => {
                let Some(arr) = v.as_array() else {
                    return Err("invalid fanout task identity, context or dependencies".to_string());
                };
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(
                            "invalid fanout task identity, context or dependencies".to_string()
                        );
                    };
                    out.push(s.to_string());
                }
                out
            }
        };

        let mut role_params = Map::new();
        for key in ["objective", "model_override", "tools"] {
            if let Some(val) = obj.get(key) {
                role_params.insert(key.into(), val.clone());
            }
        }
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        crate::specs::validate_role_params(
            role,
            identity,
            &role_params,
            "",
            &mut errors,
            &mut warnings,
        );
        if !errors.is_empty() {
            let joined = errors
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(joined);
        }

        let model_override = obj
            .get("model_override")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tools_val = obj.get("tools").cloned().unwrap_or(Value::Null);

        ids_set.insert(identity.to_string());
        objectives_set.insert(objective.trim().to_lowercase());
        deps_by_id.insert(identity.to_string(), deps.clone());

        specs.push(json!({
            "id": identity,
            "role": role,
            "objective": objective,
            "context": context,
            "depends_on": deps,
            "model_override": model_override,
            "tools": tools_val,
        }));
    }

    if objectives_set.len() != specs.len() {
        return Err("fanout tasks must have distinct objectives".to_string());
    }
    if ids_set.len() != specs.len()
        || deps_by_id
            .values()
            .any(|deps| deps.iter().any(|d| !ids_set.contains(d)))
    {
        return Err("fanout contains duplicate ids or unknown dependencies".to_string());
    }

    // Kahn's algorithm cycle check matching lib/swarm/planner.py::resolve_execution_order.
    let mut in_degree: BTreeMap<String, usize> = ids_set.iter().map(|id| (id.clone(), 0)).collect();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, deps) in &deps_by_id {
        for dep in deps {
            if ids_set.contains(dep) {
                *in_degree.entry(id.clone()).or_insert(0) += 1;
                dependents.entry(dep.clone()).or_default().push(id.clone());
            }
        }
    }
    let mut remaining: BTreeSet<String> = ids_set;
    while !remaining.is_empty() {
        let wave: Vec<String> = remaining
            .iter()
            .filter(|id| in_degree.get(*id).copied().unwrap_or(0) == 0)
            .cloned()
            .collect();
        if wave.is_empty() {
            let cycle_ids: Vec<String> = remaining.into_iter().collect();
            return Err(format!(
                "Cycle detected in dependency graph — cannot schedule. Involved IDs: {}",
                crate::specs::py_str_list_repr(&cycle_ids)
            ));
        }
        for sid in wave {
            remaining.remove(&sid);
            if let Some(children) = dependents.get(&sid) {
                for child in children {
                    if let Some(deg) = in_degree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
    }

    Ok(Value::Array(specs))
}

#[allow(dead_code)]
fn _keep_py_str_repr() -> String {
    py_str_repr("")
}
