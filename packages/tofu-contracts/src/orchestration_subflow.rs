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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubflowSource<'a> {
    Embedded(&'a Value),
    Reference(&'a str),
}

/// Resolve a subflow node's `params` to either an embedded `definition` object
/// or a non-empty stored `ref` — never both. Rejecting dual `ref` + `definition`
/// ensures validators and expanders cannot disagree on which source governs the
/// subflow node.
pub fn resolve_subflow_source<'a>(
    subflow_id: &Value,
    params: &'a Map<String, Value>,
) -> Result<SubflowSource<'a>, SubflowExpansionError> {
    let definition = params.get("definition").filter(|v| !v.is_null());
    let reference = params.get("ref").filter(|v| !v.is_null());
    match (definition, reference) {
        (Some(_), Some(ref_val)) => Err(SubflowExpansionError::InvalidReference {
            node: subflow_id.clone(),
            reference: ref_val.clone(),
        }),
        (Some(def_val), None) => {
            if def_val.is_object() {
                Ok(SubflowSource::Embedded(def_val))
            } else {
                Err(SubflowExpansionError::InvalidReference {
                    node: subflow_id.clone(),
                    reference: def_val.clone(),
                })
            }
        }
        (None, Some(ref_val)) => match ref_val.as_str().filter(|s| !s.is_empty()) {
            Some(ref_str) => Ok(SubflowSource::Reference(ref_str)),
            None => Err(SubflowExpansionError::UnresolvedReference {
                node: subflow_id.clone(),
                reference: ref_val.clone(),
            }),
        },
        (None, None) => Err(SubflowExpansionError::UnresolvedReference {
            node: subflow_id.clone(),
            reference: Value::Null,
        }),
    }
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
        let child_raw = match resolve_subflow_source(&subflow_id_val, &params)? {
            SubflowSource::Embedded(def_val) => def_val.clone(),
            SubflowSource::Reference(ref_str) => match resolved_refs.get(ref_str) {
                Some(resolved) if resolved.is_object() => resolved.clone(),
                Some(_) => {
                    return Err(SubflowExpansionError::InvalidReference {
                        node: subflow_id_val,
                        reference: Value::String(ref_str.to_owned()),
                    });
                }
                None => {
                    return Err(SubflowExpansionError::UnresolvedReference {
                        node: subflow_id_val,
                        reference: Value::String(ref_str.to_owned()),
                    });
                }
            },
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

#[cfg(test)]
mod tests {
    use super::*;

    fn noop_layout(_: &mut Value) {}

    #[test]
    fn subflow_scope_and_isolated_passthrough_leave_graph_unchanged() {
        assert_eq!(
            subflow_scope(&json!({"params": {"scope": "isolated"}})),
            "isolated"
        );
        assert_eq!(
            subflow_scope(&json!({"params": {"scope": "inline"}})),
            "inline"
        );
        assert_eq!(subflow_scope(&json!({})), "inline");

        let isolated = json!({
            "schema": SCHEMA_ID,
            "name": "parent",
            "nodes": [
                {"id": "s", "type": "control", "kind": "start"},
                {"id": "sub", "type": "subflow", "params": {"scope": "isolated", "ref": "child"}},
                {"id": "e", "type": "control", "kind": "stop"},
            ],
            "edges": [{"from": "s", "to": "sub"}, {"from": "sub", "to": "e"}],
        });
        let out =
            expand_subflows(&isolated, &Map::new(), 0, &noop_layout).expect("isolated unchanged");
        assert_eq!(out, isolated);
    }

    #[test]
    fn expands_inline_ref_splices_passthrough_and_preserves_branch_edge_order() {
        // Child with a branch node whose first edge goes to stop and second edge goes to an inner barrier.
        let child_branch = json!({
            "nodes": [
                {"id": "cs", "type": "control", "kind": "start"},
                {"id": "br", "type": "control", "kind": "branch"},
                {"id": "alt", "type": "control", "kind": "barrier"},
                {"id": "ce", "type": "control", "kind": "stop"},
            ],
            "edges": [
                {"from": "cs", "to": "br"},
                {"from": "br", "to": "ce"},
                {"from": "br", "to": "alt"},
                {"from": "alt", "to": "ce"},
            ]
        });
        let parent = json!({
            "name": "with-branch-subflow",
            "nodes": [
                {"id": "s", "type": "control", "kind": "start"},
                {"id": "sf", "type": "subflow", "params": {"ref": "branch_child"}},
                {"id": "e", "type": "control", "kind": "stop"},
            ],
            "edges": [
                {"from": "s", "to": "sf"},
                {"from": "sf", "to": "e"},
            ]
        });
        let mut refs = Map::new();
        refs.insert("branch_child".into(), child_branch);

        let layout_called = std::sync::atomic::AtomicBool::new(false);
        let expanded = expand_subflows(&parent, &refs, 0, &|val| {
            layout_called.store(true, std::sync::atomic::Ordering::SeqCst);
            val["laidOut"] = json!(true);
        })
        .expect("branch subflow expands");
        assert!(layout_called.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(expanded["schema"], SCHEMA_ID);
        assert_eq!(expanded["laidOut"], true);

        let node_ids: Vec<&str> = expanded["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(node_ids, vec!["s", "sf/br", "sf/alt", "e"]);

        // Authored branch order preserved: sf/br -> e comes BEFORE sf/br -> sf/alt.
        let br_targets: Vec<&str> = expanded["edges"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["from"] == "sf/br")
            .map(|e| e["to"].as_str().unwrap())
            .collect();
        assert_eq!(br_targets, vec!["e", "sf/alt"]);

        // Empty start->stop inline subflow splices a synthetic barrier node.
        let empty_child = json!({
            "nodes": [
                {"id": "cs", "type": "control", "kind": "start"},
                {"id": "ce", "type": "control", "kind": "stop"},
            ],
            "edges": [{"from": "cs", "to": "ce"}],
        });
        let passthrough_parent = json!({
            "nodes": [
                {"id": "s", "type": "control", "kind": "start"},
                {"id": "p", "type": "subflow", "params": {"definition": empty_child}},
                {"id": "e", "type": "control", "kind": "stop"},
            ],
            "edges": [{"from": "s", "to": "p"}, {"from": "p", "to": "e"}],
        });
        let spliced = expand_subflows(&passthrough_parent, &Map::new(), 0, &noop_layout)
            .expect("empty subflow splices passthrough barrier");
        let ids: Vec<&str> = spliced["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["s", "p/cs", "e"]);
        assert_eq!(
            spliced["edges"],
            json!([{"from": "s", "to": "p/cs"}, {"from": "p/cs", "to": "e"}])
        );
    }

    #[test]
    fn refuses_depth_overflow_unresolved_and_invalid_references() {
        let simple = json!({"nodes": [], "edges": []});
        assert!(matches!(
            expand_subflows(&simple, &Map::new(), MAX_SUBFLOW_DEPTH + 1, &noop_layout),
            Err(SubflowExpansionError::Depth)
        ));

        let with_ref = json!({
            "nodes": [{"id": "sf", "type": "subflow", "params": {"ref": "missing"}}],
            "edges": []
        });
        assert!(matches!(
            expand_subflows(&with_ref, &Map::new(), 0, &noop_layout),
            Err(SubflowExpansionError::UnresolvedReference { ref node, ref reference })
                if node == "sf" && reference == "missing"
        ));

        let mut bad_refs = Map::new();
        bad_refs.insert("missing".into(), json!("not-an-object"));
        assert!(matches!(
            expand_subflows(&with_ref, &bad_refs, 0, &noop_layout),
            Err(SubflowExpansionError::InvalidReference { ref node, ref reference })
                if node == "sf" && reference == "missing"
        ));

        // Dual ref + definition must be rejected so validator and expander cannot disagree.
        let dual_source = json!({
            "nodes": [{
                "id": "sf",
                "type": "subflow",
                "params": {
                    "ref": "child",
                    "definition": {"nodes": [], "edges": []}
                }
            }],
            "edges": []
        });
        let mut valid_refs = Map::new();
        valid_refs.insert("child".into(), json!({"nodes": [], "edges": []}));
        assert!(matches!(
            expand_subflows(&dual_source, &valid_refs, 0, &noop_layout),
            Err(SubflowExpansionError::InvalidReference { ref node, ref reference })
                if node == "sf" && reference == "child"
        ));

        // Non-object embedded definition must also fail closed.
        let bad_def = json!({
            "nodes": [{
                "id": "sf",
                "type": "subflow",
                "params": {"definition": "not-an-object"}
            }],
            "edges": []
        });
        assert!(matches!(
            expand_subflows(&bad_def, &Map::new(), 0, &noop_layout),
            Err(SubflowExpansionError::InvalidReference { ref node, ref reference })
                if node == "sf" && reference == "not-an-object"
        ));
    }
}
