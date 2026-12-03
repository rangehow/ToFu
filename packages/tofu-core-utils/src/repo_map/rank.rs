//! Weighted CSR PageRank (`sumbd`) and reference-count fallback scoring for `repo_map`.
//!
//! Matches NetworkX's SciPy PageRank semantics identically:
//!   - row-normalized edge weights
//!   - uniform initial distribution `1 / n`
//!   - personalized dangling-node mass redistribution
//!   - damping factor `0.85`
//!   - node-scaled L1 convergence check `sum(|new - old|) < n * tolerance`

use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::repo_map::catalog::is_test_path;
use crate::repo_map::wire::PyStr;

pub const DAMPING: f64 = 0.85;

/// Solve weighted CSR PageRank; returns `RuntimeError` on non-convergence and
/// `ValueError` on malformed inputs.
pub fn pagerank_solve(
    offsets: &[usize],
    targets: &[usize],
    weights: &[f64],
    personal: &[f64],
    tolerance: f64,
    maximum_iterations: usize,
) -> CoreUtilsResult<Vec<f64>> {
    let nodes = personal.len();
    if nodes == 0 {
        if offsets.len() != 1 || offsets[0] != 0 || !targets.is_empty() || !weights.is_empty() {
            return Err(CoreUtilsError::value_error("invalid empty CSR graph"));
        }
        return Ok(Vec::new());
    }
    if offsets.len() != nodes + 1 {
        return Err(CoreUtilsError::value_error(
            "offsets length must equal nodes + 1",
        ));
    }
    if targets.len() != weights.len() {
        return Err(CoreUtilsError::value_error(
            "targets and weights must have equal length",
        ));
    }
    if !tolerance.is_finite() || tolerance <= 0.0 {
        return Err(CoreUtilsError::value_error(
            "tolerance must be positive and finite",
        ));
    }

    let mut personal_total = 0.0f64;
    for &v in personal {
        if !v.is_finite() || v < 0.0 {
            return Err(CoreUtilsError::value_error(
                "personalisation weights must be non-negative and finite",
            ));
        }
        personal_total += v;
    }
    if personal_total <= 0.0 || !personal_total.is_finite() {
        return Err(CoreUtilsError::value_error(
            "personalisation sum must be positive",
        ));
    }

    let teleport: Vec<f64> = personal.iter().map(|&v| v / personal_total).collect();
    let mut rows: Vec<Vec<(usize, f64)>> = Vec::with_capacity(nodes);
    let mut dangling: Vec<usize> = Vec::new();
    let edge_count = targets.len();

    for row in 0..nodes {
        let start = offsets[row];
        let end = offsets[row + 1];
        if start > end || end > edge_count {
            return Err(CoreUtilsError::value_error("invalid CSR row offsets"));
        }
        let mut total = 0.0f64;
        for (&t, &w) in targets[start..end].iter().zip(&weights[start..end]) {
            if t >= nodes || !w.is_finite() || w < 0.0 {
                return Err(CoreUtilsError::value_error(
                    "invalid CSR target or edge weight",
                ));
            }
            total += w;
        }
        if total == 0.0 {
            dangling.push(row);
            rows.push(Vec::new());
        } else {
            let reciprocal = 1.0 / total;
            let row_edges: Vec<(usize, f64)> = targets[start..end]
                .iter()
                .zip(&weights[start..end])
                .map(|(&t, &w)| (t, w * reciprocal))
                .collect();
            rows.push(row_edges);
        }
    }

    let mut previous = vec![1.0 / (nodes as f64); nodes];
    let threshold = (nodes as f64) * tolerance;
    for _ in 0..maximum_iterations {
        let mut following = vec![0.0f64; nodes];
        for (row, edges) in rows.iter().enumerate() {
            let mass = previous[row];
            for &(target, share) in edges {
                following[target] += mass * share;
            }
        }
        let dangling_mass: f64 = dangling.iter().map(|&row| previous[row]).sum();
        let mut delta = 0.0f64;
        for ((slot, &prev), &share) in following.iter_mut().zip(&previous).zip(&teleport) {
            let next_val = DAMPING * (*slot + dangling_mass * share) + (1.0 - DAMPING) * share;
            delta += (next_val - prev).abs();
            *slot = next_val;
        }
        if delta < threshold {
            return Ok(following);
        }
        previous = following;
    }

    Err(CoreUtilsError::runtime_error(
        "PageRank failed to converge within iteration limit",
    ))
}

struct BuiltGraph {
    offsets: Vec<usize>,
    targets: Vec<usize>,
    weights: Vec<f64>,
    personal: Vec<f64>,
    file_nodes: Vec<(String, usize, bool)>,
}

fn parse_string_set_map(val: Option<&Value>) -> HashMap<String, HashSet<String>> {
    let mut out = HashMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in obj {
        if let Some(arr) = v.as_array() {
            let set: HashSet<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            out.insert(k.clone(), set);
        }
    }
    out
}

fn build_canonical_graph(
    definitions: &HashMap<String, HashSet<String>>,
    references: &HashMap<String, HashSet<String>>,
    chat_rel_paths: &HashSet<String>,
) -> CoreUtilsResult<Option<BuiltGraph>> {
    // Deterministic ordering over identifiers and paths.
    let mut idents: Vec<&String> = definitions.keys().collect();
    idents.sort();

    let mut indices: IndexMap<String, usize> = IndexMap::new();
    let mut adjacency: Vec<Vec<(usize, f64)>> = Vec::new();
    let node_index = |name: String,
                      indices: &mut IndexMap<String, usize>,
                      adjacency: &mut Vec<Vec<(usize, f64)>>|
     -> usize {
        if let Some(&idx) = indices.get(&name) {
            return idx;
        }
        let idx = indices.len();
        indices.insert(name, idx);
        adjacency.push(Vec::new());
        idx
    };

    for ident in idents {
        let Some(definers) = definitions.get(ident) else {
            continue;
        };
        if definers.is_empty() {
            continue;
        }
        let mut referencers: Vec<&String> = match references.get(ident) {
            Some(refs) => refs.iter().filter(|p| !definers.contains(*p)).collect(),
            None => Vec::new(),
        };
        if referencers.is_empty() {
            continue;
        }
        referencers.sort();
        let mut sorted_definers: Vec<&String> = definers.iter().collect();
        sorted_definers.sort();

        let def_w = sorted_definers.len() as f64;
        let ref_w = referencers.len() as f64;
        let ident_node_name = format!("ident:{ident}");

        for path in &referencers {
            let src = node_index(format!("file:{path}"), &mut indices, &mut adjacency);
            let dst = node_index(ident_node_name.clone(), &mut indices, &mut adjacency);
            adjacency[src].push((dst, def_w));
        }
        for path in &sorted_definers {
            let src = node_index(ident_node_name.clone(), &mut indices, &mut adjacency);
            let dst = node_index(format!("file:{path}"), &mut indices, &mut adjacency);
            adjacency[src].push((dst, ref_w));
        }
    }

    if indices.is_empty() {
        return Ok(None);
    }

    let mut offsets = Vec::with_capacity(adjacency.len() + 1);
    offsets.push(0);
    let mut targets = Vec::new();
    let mut weights = Vec::new();
    for mut row in adjacency {
        row.sort_by_key(|(t, _)| *t);
        for (t, w) in row {
            targets.push(t);
            weights.push(w);
        }
        offsets.push(targets.len());
    }

    let mut personal_map: HashMap<usize, f64> = HashMap::new();
    for path in chat_rel_paths {
        let key = format!("file:{path}");
        if let Some(&idx) = indices.get(&key) {
            personal_map.insert(idx, 50.0);
        }
    }
    let n = indices.len();
    let personal = if personal_map.is_empty() {
        vec![1.0; n]
    } else {
        (0..n)
            .map(|i| personal_map.get(&i).copied().unwrap_or(0.0))
            .collect()
    };

    let mut file_nodes = Vec::new();
    for (name, idx) in indices {
        if let Some(path_wire) = name.strip_prefix("file:") {
            let ps = PyStr::from_wire(path_wire)?;
            file_nodes.push((path_wire.to_string(), idx, is_test_path(&ps)));
        }
    }

    Ok(Some(BuiltGraph {
        offsets,
        targets,
        weights,
        personal,
        file_nodes,
    }))
}

pub fn op_pagerank_solve(payload: &Value) -> CoreUtilsResult<Value> {
    let parse_usize_vec = |key: &str| -> CoreUtilsResult<Vec<usize>> {
        let arr = payload
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| CoreUtilsError::value_error(format!("{key} must be a list")))?;
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let n = v.as_u64().ok_or_else(|| {
                CoreUtilsError::value_error(format!("{key} must contain non-negative integers"))
            })?;
            out.push(n as usize);
        }
        Ok(out)
    };
    let parse_f64_vec = |key: &str| -> CoreUtilsResult<Vec<f64>> {
        let arr = payload
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| CoreUtilsError::value_error(format!("{key} must be a list")))?;
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let f = v.as_f64().ok_or_else(|| {
                CoreUtilsError::value_error(format!("{key} must contain numbers"))
            })?;
            out.push(f);
        }
        Ok(out)
    };

    let offsets = parse_usize_vec("offsets")?;
    let targets = parse_usize_vec("targets")?;
    let weights = parse_f64_vec("weights")?;
    let personal = parse_f64_vec("personal")?;
    let tolerance = payload
        .get("tolerance")
        .and_then(Value::as_f64)
        .unwrap_or(1e-6);
    let maximum_iterations = payload
        .get("maximum_iterations")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(100);

    let scores = pagerank_solve(
        &offsets,
        &targets,
        &weights,
        &personal,
        tolerance,
        maximum_iterations,
    )?;
    Ok(Value::Array(scores.into_iter().map(|v| json!(v)).collect()))
}

pub fn op_build_rank_graph(payload: &Value) -> CoreUtilsResult<Value> {
    let definitions = parse_string_set_map(payload.get("definitions"));
    let references = parse_string_set_map(payload.get("references"));
    let chat: HashSet<String> = payload
        .get("chat_rel_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let Some(g) = build_canonical_graph(&definitions, &references, &chat)? else {
        return Ok(json!({ "empty": true }));
    };

    let file_nodes: Vec<Value> = g
        .file_nodes
        .into_iter()
        .map(|(path, idx, is_test)| json!([path, idx, is_test]))
        .collect();

    Ok(json!({
        "empty": false,
        "offsets": g.offsets,
        "targets": g.targets,
        "weights": g.weights,
        "personal": g.personal,
        "file_nodes": file_nodes,
    }))
}

pub fn op_sumbd_score(payload: &Value) -> CoreUtilsResult<Value> {
    let definitions = parse_string_set_map(payload.get("definitions"));
    let references = parse_string_set_map(payload.get("references"));
    let chat: HashSet<String> = payload
        .get("chat_rel_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let Some(g) = build_canonical_graph(&definitions, &references, &chat)? else {
        return Ok(Value::Object(Map::new()));
    };

    let values = pagerank_solve(&g.offsets, &g.targets, &g.weights, &g.personal, 1e-6, 100)?;
    let mut scores = Map::with_capacity(g.file_nodes.len());
    for (path, idx, is_test) in g.file_nodes {
        let factor = if is_test { 0.2 } else { 1.0 };
        scores.insert(path, json!(values[idx] * factor));
    }
    Ok(Value::Object(scores))
}

pub fn op_ensure_scores(payload: &Value) -> CoreUtilsResult<Value> {
    let tagged_files = payload
        .get("tagged_files")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("tagged_files must be a list"))?;
    let scores_obj = payload
        .get("scores")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("scores must be an object"))?;

    let mut lowest: Option<f64> = None;
    let mut out = Map::with_capacity(scores_obj.len() + tagged_files.len());
    for (k, v) in scores_obj {
        if let Some(f) = v.as_f64() {
            lowest = Some(match lowest {
                Some(cur) => cur.min(f),
                None => f,
            });
            out.insert(k.clone(), json!(f));
        }
    }
    let neutral = (lowest.unwrap_or(0.0) * 0.1).max(1e-12);
    for item in tagged_files {
        if let Some(path) = item.as_str() {
            if !out.contains_key(path) {
                out.insert(path.to_string(), json!(neutral));
            }
        }
    }
    Ok(Value::Object(out))
}

pub fn op_fallback_scores(payload: &Value) -> CoreUtilsResult<Value> {
    let defined_idents = payload
        .get("defined_idents")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("defined_idents must be a list"))?;
    let references = parse_string_set_map(payload.get("references"));
    let defines = parse_string_set_map(payload.get("defines"));

    let mut scores: BTreeMap<String, f64> = BTreeMap::new();
    for item in defined_idents {
        let Some(ident) = item.as_str() else {
            continue;
        };
        let Some(definers) = defines.get(ident) else {
            continue;
        };
        let n_refs = match references.get(ident) {
            Some(refs) => refs.iter().filter(|p| !definers.contains(*p)).count() as f64,
            None => 0.0,
        };
        for definer in definers {
            *scores.entry(definer.clone()).or_insert(0.0) += n_refs;
        }
    }

    let mut out = Map::with_capacity(scores.len());
    for (k, v) in scores {
        out.insert(k, json!(v));
    }
    Ok(Value::Object(out))
}
