//! Canonical graph topology for embedded orchestration subflows.
//!
//! The execution planner applies canvas layout through a callback. Storage
//! authorities use the same topology to verify durable branch choices.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

pub const SCHEMA_ID: &str = "tofu.orchestration/v1";
pub const MAX_SUBFLOW_DEPTH: usize = 5;

#[derive(Debug)]
pub enum SubflowExpansionError {
    Depth,
    InvalidReference { node: Value, reference: Value },
    UnresolvedReference { node: Value, reference: Value },
    InconsistentBranchEdges,
}

pub fn subflow_scope(node: &Value) -> &'static str {
    match node["params"]["scope"].as_str() {
        Some("isolated") => "isolated",
        _ => "inline",
    }
}

pub fn expand_subflows(
    definition: &Value,
    resolved_refs: &Map<String, Value>,
    depth: usize,
    layout: &impl Fn(&mut Value),
) -> Result<Value, SubflowExpansionError> {
    if depth > MAX_SUBFLOW_DEPTH {
        return Err(SubflowExpansionError::Depth);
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
                && subflow_scope(node) == "inline"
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
        if subflow_scope(&node) == "isolated" {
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
                        return Err(SubflowExpansionError::InvalidReference {
                            node: subflow_id_val,
                            reference: ref_val,
                        });
                    }
                    None => {
                        return Err(SubflowExpansionError::UnresolvedReference {
                            node: subflow_id_val,
                            reference: ref_val,
                        });
                    }
                }
            }
        };

        let child = expand_subflows(&child_raw, resolved_refs, depth + 1, layout)?;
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
            out_nodes
                .push(json!({"id": prefixed(passthrough), "type": "control", "kind": "barrier"}));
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

        let branch_nodes: HashSet<&str> = child_nodes
            .iter()
            .filter(|node| node["kind"] == "branch")
            .filter_map(|node| node["id"].as_str())
            .collect();
        let mut branch_edges: HashMap<String, VecDeque<Value>> = HashMap::new();
        let parent_successors: Vec<Value> = out_edges
            .iter()
            .filter(|edge| edge["from"].as_str() == Some(subflow_id.as_str()))
            .map(|edge| edge["to"].clone())
            .collect();
        for child_edge in &child_edges {
            let source = child_edge.get("from").and_then(Value::as_str).unwrap_or("");
            let target = child_edge.get("to").and_then(Value::as_str).unwrap_or("");
            if child_starts.contains(source)
                || child_stops.contains(source)
                || child_starts.contains(target)
            {
                continue;
            }
            if child_stops.contains(target) {
                if branch_nodes.contains(source) {
                    let order = branch_edges.entry(prefixed(source)).or_default();
                    order.extend(parent_successors.iter().map(|target| {
                        json!({
                            "from": prefixed(source), "to": target,
                        })
                    }));
                }
                continue;
            }
            if branch_nodes.contains(source) {
                branch_edges
                    .entry(prefixed(source))
                    .or_default()
                    .push_back(json!({
                        "from": prefixed(source), "to": prefixed(target),
                    }));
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
        // Rewiring places child exits at the parent edge positions. Restore
        // each branch's authored successor order across those position slots.
        for edge in &mut rewired {
            if let Some(order) = edge["from"]
                .as_str()
                .and_then(|source| branch_edges.get_mut(source))
            {
                let Some(next) = order.pop_front() else {
                    return Err(SubflowExpansionError::InconsistentBranchEdges);
                };
                *edge = next;
            }
        }
        if branch_edges.values().any(|order| !order.is_empty()) {
            return Err(SubflowExpansionError::InconsistentBranchEdges);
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
    layout(&mut result);
    Ok(result)
}
