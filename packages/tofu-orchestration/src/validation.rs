//! Whole-definition validation, node/edge/subflow/topology diagnostics,
//! definition inspection & preparation, and execution/chat presentation
//! projections.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::graph::compile_plan;
use crate::io_plane::{coerce_list, validate_node_io};
use crate::specs::{
    canonicalize_definition_field_values, control_kinds_map, is_known_role, is_verifier_role,
    join_json_pointer, json_pointer_path, py_repr, py_str_list_repr, py_str_repr,
    resolve_node_runtime_param, role_param_schema, validate_control_params, validate_role_params,
    Diagnostic, MAX_NAME_LEN, MAX_NODES, MAX_OBJECTIVE_LEN, MAX_SUBFLOW_DEPTH, ROLE_EXECUTION_KEYS,
    SCHEMA_ID, VALID_EMITS, VALID_ISOLATION, VALID_SCOPES, VALID_TIERS,
};

pub const INSPECTION_FORMAT: &str = "tofu.orchestration.inspection/v1";

fn sorted_valid_emits() -> Vec<&'static str> {
    let mut v = VALID_EMITS.to_vec();
    v.sort_unstable();
    v
}

fn sorted_valid_scopes() -> Vec<&'static str> {
    let mut v = VALID_SCOPES.to_vec();
    v.sort_unstable();
    v
}

// ── Subflow validation (_subflow_contract) ───────────────────────────

pub fn report_nested_verdict(
    verdict: &Value,
    message_prefix: &str,
    path_prefix: &str,
    fallback_code_prefix: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let diagnostics = verdict
        .get("diagnostics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for (severity, key) in [("error", "errors"), ("warning", "warnings")] {
        let metadata: Vec<&Map<String, Value>> = diagnostics
            .iter()
            .filter_map(Value::as_object)
            .filter(|d| d.get("severity").and_then(Value::as_str) == Some(severity))
            .collect();
        let messages = verdict
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (index, msg_val) in messages.iter().enumerate() {
            let message = msg_val
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| msg_val.to_string());
            let diag = metadata.get(index).copied();
            let code = diag
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("{fallback_code_prefix}.{severity}"));
            let child_path = diag
                .and_then(|d| d.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let full_path = join_json_pointer(path_prefix, child_path);
            let full_msg = format!("{message_prefix}{message}");
            if severity == "error" {
                errors.push(Diagnostic::error(&code, full_path, full_msg));
            } else {
                warnings.push(Diagnostic::warning(&code, full_path, full_msg));
            }
        }
    }
}

pub fn validate_subflow_node_impl(
    where_label: &str,
    params: &Map<String, Value>,
    depth: usize,
    seen_refs: &BTreeSet<String>,
    path: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let params_path = if path.is_empty() {
        "/params".to_string()
    } else {
        format!("{path}/params")
    };

    if let Some(emits) = params.get("emits") {
        if !emits.is_null() {
            let valid = emits.as_str().is_some_and(|e| VALID_EMITS.contains(&e));
            if !valid {
                errors.push(Diagnostic::error(
                    "subflow.emits.invalid",
                    json_pointer_path(&params_path, &["emits"]),
                    format!(
                        "{where_label} invalid emits {} (expected one of {})",
                        py_repr(emits),
                        py_str_list_repr(&sorted_valid_emits())
                    ),
                ));
            }
        }
    }

    if let Some(scope) = params.get("scope") {
        if !scope.is_null() {
            let valid = scope.as_str().is_some_and(|s| VALID_SCOPES.contains(&s));
            if !valid {
                errors.push(Diagnostic::error(
                    "subflow.scope.invalid",
                    json_pointer_path(&params_path, &["scope"]),
                    format!(
                        "{where_label} invalid scope {} (expected one of {})",
                        py_repr(scope),
                        py_str_list_repr(&sorted_valid_scopes())
                    ),
                ));
            }
        }
    }

    let child = params.get("definition").filter(|v| !v.is_null());
    let ref_val = params.get("ref").filter(|v| !v.is_null());
    if child.is_none() && ref_val.is_none() {
        errors.push(Diagnostic::error(
            "subflow.source.required",
            params_path,
            format!(
                "{where_label} subflow needs params.definition (embedded) or params.ref (stored id)"
            ),
        ));
        return;
    }

    if child.is_some() && ref_val.is_some() {
        errors.push(Diagnostic::error(
            "subflow.source.ambiguous",
            params_path.clone(),
            format!("{where_label} subflow cannot specify both params.definition and params.ref"),
        ));
    }

    if let Some(rv) = ref_val {
        match rv.as_str() {
            Some(s) if !s.is_empty() => {
                if seen_refs.contains(s) {
                    errors.push(Diagnostic::error(
                        "subflow.ref.recursive",
                        json_pointer_path(&params_path, &["ref"]),
                        format!(
                            "{where_label} subflow ref {} is recursive (references an ancestor flow)",
                            py_str_repr(s)
                        ),
                    ));
                }
            }
            _ => {
                errors.push(Diagnostic::error(
                    "subflow.ref.required",
                    json_pointer_path(&params_path, &["ref"]),
                    format!("{where_label} subflow ref must be a non-empty string"),
                ));
            }
        }
        if child.is_none() {
            return;
        }
    }

    let child_depth = depth + 1;
    if child_depth > MAX_SUBFLOW_DEPTH {
        errors.push(Diagnostic::error(
            "subflow.depth.exceeded",
            json_pointer_path(&params_path, &["definition"]),
            format!(
                "{where_label} subflow nesting exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})"
            ),
        ));
        return;
    }

    if let Some(child_def) = child {
        let mut next_seen = seen_refs.clone();
        if let Some(cid) = child_def
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            next_seen.insert(cid.to_owned());
        }
        let verdict = validate_definition(child_def, child_depth, &next_seen);
        report_nested_verdict(
            &verdict,
            &format!("{where_label} subflow: "),
            &json_pointer_path(&params_path, &["definition"]),
            "subflow.child",
            errors,
            warnings,
        );
    }
}

// ── Node validation (_node_validation) ───────────────────────────────

pub struct NodeValidationResult {
    pub ids: BTreeSet<String>,
    pub kind_counts: BTreeMap<String, usize>,
    pub role_count: usize,
    pub id_to_node: BTreeMap<String, Value>,
}

pub fn validate_nodes_impl(
    nodes: &[Value],
    depth: usize,
    seen_refs: &BTreeSet<String>,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) -> NodeValidationResult {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut kind_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut role_count: usize = 0;
    let control_kinds = control_kinds_map();

    for (index, node) in nodes.iter().enumerate() {
        let mut where_label = format!("node[{index}]");
        let node_path = format!("/nodes/{index}");
        let Some(node_obj) = node.as_object() else {
            errors.push(Diagnostic::error(
                "node.type.object",
                node_path,
                format!("{where_label} must be an object"),
            ));
            continue;
        };
        let node_id = match node_obj.get("id").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => {
                errors.push(Diagnostic::error(
                    "node.id.required",
                    json_pointer_path(&node_path, &["id"]),
                    format!("{where_label} missing string id"),
                ));
                continue;
            }
        };
        where_label = format!("node {}", py_str_repr(&node_id));
        if ids.contains(&node_id) {
            errors.push(Diagnostic::error(
                "node.id.duplicate",
                json_pointer_path(&node_path, &["id"]),
                format!("duplicate node id {}", py_str_repr(&node_id)),
            ));
        }
        ids.insert(node_id.clone());

        let node_type_val = node_obj.get("type").cloned().unwrap_or(Value::Null);
        let node_type = node_type_val.as_str();
        let params: Map<String, Value> = match node_obj.get("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => {
                errors.push(Diagnostic::error(
                    "node.params.type.object",
                    json_pointer_path(&node_path, &["params"]),
                    format!("{where_label} params must be an object"),
                ));
                Map::new()
            }
        };

        match node_type {
            Some("role") => {
                role_count += 1;
                let role_val = node_obj.get("role");
                let role_str = match role_val.and_then(Value::as_str) {
                    Some(r) if !r.is_empty() => {
                        if !is_known_role(r) {
                            warnings.push(Diagnostic::warning(
                                "role.unknown",
                                json_pointer_path(&node_path, &["role"]),
                                format!(
                                    "{where_label} unknown role {} (engine may not map it until registered)",
                                    py_str_repr(r)
                                ),
                            ));
                        }
                        r
                    }
                    _ => {
                        errors.push(Diagnostic::error(
                            "role.required",
                            json_pointer_path(&node_path, &["role"]),
                            format!("{where_label} role node missing role"),
                        ));
                        ""
                    }
                };
                if let Some(tier) = params.get("tier") {
                    if !tier.is_null() {
                        let valid = tier.as_str().is_some_and(|t| VALID_TIERS.contains(&t));
                        if !valid {
                            errors.push(Diagnostic::error(
                                "role.tier.invalid",
                                json_pointer_path(&node_path, &["params", "tier"]),
                                format!("{where_label} invalid tier {}", py_repr(tier)),
                            ));
                        }
                    }
                }
                if let Some(isolation) = params.get("isolation") {
                    if !isolation.is_null() {
                        let valid = isolation
                            .as_str()
                            .is_some_and(|i| VALID_ISOLATION.contains(&i));
                        if !valid {
                            errors.push(Diagnostic::error(
                                "role.isolation.invalid",
                                json_pointer_path(&node_path, &["params", "isolation"]),
                                format!("{where_label} invalid isolation {}", py_repr(isolation)),
                            ));
                        }
                    }
                }
                if let Some(objective) = params.get("objective").and_then(Value::as_str) {
                    if objective.chars().count() > MAX_OBJECTIVE_LEN {
                        errors.push(Diagnostic::error(
                            "role.objective.max_length",
                            json_pointer_path(&node_path, &["params", "objective"]),
                            format!("{where_label} objective exceeds {MAX_OBJECTIVE_LEN} chars"),
                        ));
                    }
                }
                if let Some(emits) = params.get("emits") {
                    if !emits.is_null() {
                        let valid = emits.as_str().is_some_and(|e| VALID_EMITS.contains(&e));
                        if !valid {
                            errors.push(Diagnostic::error(
                                "role.emits.invalid",
                                json_pointer_path(&node_path, &["params", "emits"]),
                                format!(
                                    "{where_label} invalid emits {} (expected one of {})",
                                    py_repr(emits),
                                    py_str_list_repr(&sorted_valid_emits())
                                ),
                            ));
                        }
                    }
                }
                validate_role_params(
                    role_str,
                    &where_label,
                    &params,
                    &node_path,
                    errors,
                    warnings,
                );
            }
            Some("subflow") => {
                role_count += 1;
                validate_subflow_node_impl(
                    &where_label,
                    &params,
                    depth,
                    seen_refs,
                    &node_path,
                    errors,
                    warnings,
                );
            }
            Some("control") => {
                let kind_val = node_obj.get("kind").cloned().unwrap_or(Value::Null);
                let kind_str = kind_val.as_str();
                if let Some(k) = kind_str.filter(|k| control_kinds.contains_key(*k)) {
                    *kind_counts.entry(k.to_string()).or_insert(0) += 1;
                    validate_control_params(k, &where_label, &params, &node_path, errors, warnings);
                    if k == "artifact" {
                        let has_path = params
                            .get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty());
                        if !has_path {
                            warnings.push(Diagnostic::warning(
                                "control.artifact.path.missing",
                                json_pointer_path(&node_path, &["params", "path"]),
                                format!(
                                    "{where_label} artifact has no path — it will be recorded but unnamed"
                                ),
                            ));
                        }
                    }
                } else {
                    errors.push(Diagnostic::error(
                        "control.kind.invalid",
                        json_pointer_path(&node_path, &["kind"]),
                        format!("{where_label} invalid control kind {}", py_repr(&kind_val)),
                    ));
                }
            }
            _ => {
                errors.push(Diagnostic::error(
                    "node.type.invalid",
                    json_pointer_path(&node_path, &["type"]),
                    format!(
                        "{where_label} invalid type {} (expected 'role', 'subflow' or 'control')",
                        py_repr(&node_type_val)
                    ),
                ));
            }
        }
    }

    for (kind, config) in &control_kinds {
        if config.get("single").and_then(Value::as_bool) == Some(true) {
            let count = kind_counts.get(kind).copied().unwrap_or(0);
            if count > 1 {
                errors.push(Diagnostic::error(
                    "control.kind.max_instances",
                    "/nodes".to_string(),
                    format!(
                        "at most one {} node allowed (found {count})",
                        py_str_repr(kind)
                    ),
                ));
            }
        }
    }

    let mut id_to_node: BTreeMap<String, Value> = BTreeMap::new();
    for node in nodes {
        if let Some(obj) = node.as_object() {
            if let Some(nid) = obj.get("id").and_then(Value::as_str) {
                id_to_node.insert(nid.to_string(), node.clone());
            }
        }
    }

    for (index, node) in nodes.iter().enumerate() {
        let Some(obj) = node.as_object() else {
            continue;
        };
        let Some(node_id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(params) = obj.get("params").and_then(Value::as_object) {
            validate_node_io(
                &format!("node {}", py_str_repr(node_id)),
                params,
                &ids,
                &id_to_node,
                &format!("/nodes/{index}"),
                errors,
                warnings,
            );
        }
    }

    NodeValidationResult {
        ids,
        kind_counts,
        role_count,
        id_to_node,
    }
}

// ── Edge validation (_edge_validation) ───────────────────────────────

pub fn validate_edges_impl(
    edges: &[Value],
    ids: &BTreeSet<String>,
    id_to_node: &BTreeMap<String, Value>,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (index, edge) in edges.iter().enumerate() {
        let edge_path = format!("/edges/{index}");
        let Some(edge_obj) = edge.as_object() else {
            errors.push(Diagnostic::error(
                "edge.type.object",
                edge_path,
                format!("edge[{index}] must be an object"),
            ));
            continue;
        };
        let source_val = edge_obj.get("from").cloned().unwrap_or(Value::Null);
        let target_val = edge_obj.get("to").cloned().unwrap_or(Value::Null);
        let source_str = source_val.as_str();
        let target_str = target_val.as_str();

        if !source_str.is_some_and(|s| ids.contains(s)) {
            errors.push(Diagnostic::error(
                "edge.from.unknown_node",
                json_pointer_path(&edge_path, &["from"]),
                format!(
                    "edge[{index}] from {} references unknown node",
                    py_repr(&source_val)
                ),
            ));
        }
        if !target_str.is_some_and(|t| ids.contains(t)) {
            errors.push(Diagnostic::error(
                "edge.to.unknown_node",
                json_pointer_path(&edge_path, &["to"]),
                format!(
                    "edge[{index}] to {} references unknown node",
                    py_repr(&target_val)
                ),
            ));
        }
        if source_val == target_val {
            errors.push(Diagnostic::error(
                "edge.self_loop",
                edge_path.clone(),
                format!("edge[{index}] self-loop on {}", py_repr(&source_val)),
            ));
        }
        let pair_key = (py_repr(&source_val), py_repr(&target_val));
        if seen.contains(&pair_key) {
            warnings.push(Diagnostic::warning(
                "edge.duplicate",
                edge_path.clone(),
                format!(
                    "duplicate edge {}→{}",
                    py_repr(&source_val),
                    py_repr(&target_val)
                ),
            ));
        }
        seen.insert(pair_key);

        if let Some(t) = target_str {
            if let Some(target_node) = id_to_node.get(t) {
                if target_node.get("kind").and_then(Value::as_str) == Some("start") {
                    errors.push(Diagnostic::error(
                        "edge.target.start",
                        json_pointer_path(&edge_path, &["to"]),
                        format!("edge[{index}] targets a start node (start has no input)"),
                    ));
                }
            }
        }
        if let Some(s) = source_str {
            if let Some(source_node) = id_to_node.get(s) {
                if source_node.get("kind").and_then(Value::as_str) == Some("stop") {
                    errors.push(Diagnostic::error(
                        "edge.source.stop",
                        json_pointer_path(&edge_path, &["from"]),
                        format!("edge[{index}] leaves a stop node (stop has no output)"),
                    ));
                }
            }
        }
    }
}

// ── Topology diagnostics (_topology_diagnostics) ─────────────────────

pub fn parallel_verdict_channel_issues(
    nodes: &[Value],
    edges: &[Value],
    id_to_node: &Map<String, Value>,
) -> Vec<Value> {
    let mut issues: Vec<Value> = Vec::new();
    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        if let Some(nid) = node
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
        {
            index_by_id.insert(nid, idx);
        }
    }
    let mut forward: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in edges {
        let Some(eo) = edge.as_object() else {
            continue;
        };
        if let (Some(s), Some(t)) = (
            eo.get("from").and_then(Value::as_str),
            eo.get("to").and_then(Value::as_str),
        ) {
            forward.entry(s).or_default().push(t);
        }
    }

    let reachable_bounded = |start: &str, stop_at: &HashSet<&str>| -> HashSet<String> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut stack: Vec<&str> = vec![start];
        while let Some(nid) = stack.pop() {
            if stop_at.contains(nid) || !seen.insert(nid.to_string()) {
                continue;
            }
            if let Some(nexts) = forward.get(nid) {
                for &next in nexts {
                    if !stop_at.contains(next) {
                        stack.push(next);
                    }
                }
            }
        }
        seen
    };

    for (parallel_id, parallel_node) in id_to_node {
        let Some(pobj) = parallel_node.as_object() else {
            continue;
        };
        if pobj.get("type").and_then(Value::as_str) != Some("control")
            || pobj.get("kind").and_then(Value::as_str) != Some("parallel")
        {
            continue;
        }
        let branches: Vec<&str> = forward
            .get(parallel_id.as_str())
            .map(|list| {
                list.iter()
                    .copied()
                    .filter(|nid| id_to_node.contains_key(*nid))
                    .collect()
            })
            .unwrap_or_default();
        if branches.len() < 2 {
            continue;
        }

        // First stop traversal at `parallel_id` itself so an enclosing loop's back-edge
        // cannot bounce through `parallel_id` into sibling branches and falsely mark
        // hop-2+ branch nodes as common post-join nodes.
        let stop_parallel: HashSet<&str> = HashSet::from([parallel_id.as_str()]);
        let raw_reach: Vec<HashSet<String>> = branches
            .iter()
            .map(|b| reachable_bounded(b, &stop_parallel))
            .collect();
        let mut common = raw_reach.first().cloned().unwrap_or_default();
        for set in raw_reach.iter().skip(1) {
            common = common.intersection(set).cloned().collect();
        }
        let barriers: HashSet<String> = common
            .iter()
            .filter(|nid| {
                id_to_node
                    .get(*nid)
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    == Some("barrier")
            })
            .cloned()
            .collect();

        // Bound each branch region at both `parallel_id` and any common join barrier
        // so nodes strictly inside a branch before the barrier are retained even inside loops.
        let mut stop_at: HashSet<&str> = HashSet::from([parallel_id.as_str()]);
        for b in &barriers {
            stop_at.insert(b.as_str());
        }
        let branch_reach: Vec<HashSet<String>> = branches
            .iter()
            .map(|b| reachable_bounded(b, &stop_at))
            .collect();
        let mut pre_barrier_common = branch_reach.first().cloned().unwrap_or_default();
        for set in branch_reach.iter().skip(1) {
            pre_barrier_common = pre_barrier_common.intersection(set).cloned().collect();
        }

        let mut region: HashSet<String> = HashSet::new();
        for set in &branch_reach {
            for nid in set {
                region.insert(nid.clone());
            }
        }
        for nid in &pre_barrier_common {
            region.remove(nid);
        }
        for b in &branches {
            region.insert((*b).to_string());
        }
        for b in &barriers {
            region.remove(b);
        }

        let mut offenders: Vec<String> = Vec::new();
        for nid in &region {
            let Some(node) = id_to_node.get(nid) else {
                continue;
            };
            if node.get("type").and_then(Value::as_str) != Some("role") {
                continue;
            }
            let role = node.get("role").and_then(Value::as_str).unwrap_or("");
            if is_verifier_role(role)
                || resolve_node_runtime_param(node, "isolation").as_str() == Some("shared-context")
            {
                offenders.push(nid.clone());
            }
        }
        if !offenders.is_empty() {
            offenders.sort();
            let message = format!(
                "parallel {} region contains verdict-feeding producer(s) {} (a verifier role or a \
shared-context producer) — the single-valued feedback/directive channel is consumed order-dependently across \
concurrent branches. Use fresh-context one-shot agents in a fan-out, or move the verifier/shared-context node out of the \
parallel region.",
                py_str_repr(parallel_id),
                py_str_list_repr(&offenders),
            );
            let path = match index_by_id.get(parallel_id.as_str()) {
                Some(&idx) => format!("/nodes/{idx}"),
                None => "/nodes".to_string(),
            };
            issues.push(json!({
                "code": "topology.parallel.verdict_channel_race",
                "path": path,
                "message": message,
            }));
        }
    }
    issues
}

// ── Whole-definition validator (_validate) ───────────────────────────

fn build_verdict(errors: Vec<Diagnostic>, warnings: Vec<Diagnostic>) -> Value {
    let ok = errors.is_empty();
    let err_msgs: Vec<String> = errors.iter().map(|d| d.message.clone()).collect();
    let warn_msgs: Vec<String> = warnings.iter().map(|d| d.message.clone()).collect();
    let mut diagnostics: Vec<Value> = Vec::with_capacity(errors.len() + warnings.len());
    for d in &errors {
        diagnostics.push(d.to_value());
    }
    for d in &warnings {
        diagnostics.push(d.to_value());
    }
    json!({
        "ok": ok,
        "errors": err_msgs,
        "warnings": warn_msgs,
        "diagnostics": diagnostics,
    })
}

pub fn validate_definition(defn: &Value, depth: usize, seen_refs: &BTreeSet<String>) -> Value {
    let mut errors: Vec<Diagnostic> = Vec::new();
    let mut warnings: Vec<Diagnostic> = Vec::new();

    let Some(obj) = defn.as_object() else {
        errors.push(Diagnostic::error(
            "definition.type.object",
            String::new(),
            "definition must be a JSON object".to_string(),
        ));
        return build_verdict(errors, warnings);
    };

    let schema = obj.get("schema").cloned().unwrap_or(Value::Null);
    if schema.as_str() != Some(SCHEMA_ID) {
        warnings.push(Diagnostic::warning(
            "definition.schema.unexpected",
            "/schema".to_string(),
            format!(
                "unexpected schema {} (expected {})",
                py_repr(&schema),
                py_str_repr(SCHEMA_ID)
            ),
        ));
    }

    let name_val = obj.get("name");
    match name_val.and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => {
            if name.chars().count() > MAX_NAME_LEN {
                errors.push(Diagnostic::error(
                    "definition.name.max_length",
                    "/name".to_string(),
                    format!("name exceeds {MAX_NAME_LEN} chars"),
                ));
            }
        }
        _ => {
            errors.push(Diagnostic::error(
                "definition.name.required",
                "/name".to_string(),
                "name is required and must be a non-empty string".to_string(),
            ));
        }
    }

    let nodes: Vec<Value> = match obj.get("nodes").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => {
            errors.push(Diagnostic::error(
                "definition.nodes.type.array",
                "/nodes".to_string(),
                "nodes must be an array".to_string(),
            ));
            Vec::new()
        }
    };
    let edges: Vec<Value> = match obj.get("edges").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => {
            errors.push(Diagnostic::error(
                "definition.edges.type.array",
                "/edges".to_string(),
                "edges must be an array".to_string(),
            ));
            Vec::new()
        }
    };
    if nodes.len() > MAX_NODES {
        errors.push(Diagnostic::error(
            "definition.nodes.max_items",
            "/nodes".to_string(),
            format!("too many nodes ({} > {MAX_NODES})", nodes.len()),
        ));
    }

    let mut effective_seen = seen_refs.clone();
    if let Some(def_id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        effective_seen.insert(def_id.to_owned());
    }
    let node_res = validate_nodes_impl(&nodes, depth, &effective_seen, &mut errors, &mut warnings);
    validate_edges_impl(
        &edges,
        &node_res.ids,
        &node_res.id_to_node,
        &mut errors,
        &mut warnings,
    );

    if !nodes.is_empty() {
        if node_res.kind_counts.get("start").copied().unwrap_or(0) == 0 {
            warnings.push(Diagnostic::warning(
                "topology.start.missing",
                "/nodes".to_string(),
                "no start node — the engine will not know where to begin".to_string(),
            ));
        }
        if node_res.kind_counts.get("stop").copied().unwrap_or(0) == 0 {
            warnings.push(Diagnostic::warning(
                "topology.stop.missing",
                "/nodes".to_string(),
                "no stop node — the flow has no defined terminal".to_string(),
            ));
        }
        if node_res.role_count == 0 {
            warnings.push(Diagnostic::warning(
                "topology.agent.missing",
                "/nodes".to_string(),
                "no agent nodes — the flow does no work".to_string(),
            ));
        }
        // Preserve definition insertion order of nodes in id_to_node for parallel diagnostics.
        let mut ordered_id_to_node = Map::new();
        for node in &nodes {
            if let Some(obj) = node.as_object() {
                if let Some(nid) = obj.get("id").and_then(Value::as_str) {
                    ordered_id_to_node.insert(nid.to_string(), node.clone());
                }
            }
        }
        for diag in parallel_verdict_channel_issues(&nodes, &edges, &ordered_id_to_node) {
            warnings.push(Diagnostic::warning(
                diag.get("code").and_then(Value::as_str).unwrap_or(""),
                diag.get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                diag.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ));
        }
    }

    build_verdict(errors, warnings)
}

// ── Execution & chat presentation projections ───────────────────────────

pub fn render_role_brief(node: &Value) -> String {
    let params = node
        .as_object()
        .and_then(|o| o.get("params"))
        .and_then(Value::as_object);
    let role = node
        .as_object()
        .and_then(|o| o.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let schema = role_param_schema(role);

    let mut lead = String::new();
    let mut sections: Vec<String> = Vec::new();
    for spec in schema {
        let Some(spec_obj) = spec.as_object() else {
            continue;
        };
        let Some(key) = spec_obj.get("key").and_then(Value::as_str) else {
            continue;
        };
        if ROLE_EXECUTION_KEYS.contains(&key) {
            continue;
        }
        let kind = spec_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let val = params.and_then(|p| p.get(key));
        if key == "objective" {
            lead = val
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            continue;
        }
        let heading = spec_obj
            .get("heading")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(key);
        let Some(val) = val else {
            continue;
        };
        if kind == "list" {
            let items = coerce_list(val);
            if !items.is_empty() {
                let body = items
                    .iter()
                    .map(|it| format!("- {it}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                sections.push(format!("### {heading}\n{body}"));
            }
        } else if kind == "bool" {
            if val.as_bool() == Some(true) {
                sections.push(format!("### {heading}\nYes."));
            }
        } else if matches!(kind, "text" | "textarea" | "select") {
            if let Some(s) = val.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    sections.push(format!("### {heading}\n{trimmed}"));
                }
            }
        } else if kind == "int" {
            // Note: Python's isinstance(True, int) is True (and formats True/False); handle int cleanly.
            if let Some(n) = val.as_i64() {
                sections.push(format!("### {heading}\n{n}"));
            } else if let Some(b) = val.as_bool() {
                sections.push(format!(
                    "### {heading}\n{}",
                    if b { "True" } else { "False" }
                ));
            }
        }
    }

    if sections.is_empty() {
        return lead;
    }
    let mut parts: Vec<String> = Vec::with_capacity(sections.len() + 1);
    if !lead.is_empty() {
        parts.push(lead);
    }
    parts.extend(sections);
    parts.join("\n\n")
}

pub fn first_executed_role(defn: &Value) -> Option<Value> {
    let obj = defn.as_object()?;
    let mut nodes: Map<String, Value> = Map::new();
    if let Some(arr) = obj.get("nodes").and_then(Value::as_array) {
        for node in arr {
            if let Some(nid) = node
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                nodes.insert(nid.to_string(), node.clone());
            }
        }
    }
    let mut forward: HashMap<String, Vec<String>> =
        nodes.keys().map(|nid| (nid.clone(), Vec::new())).collect();
    if let Some(edges) = obj.get("edges").and_then(Value::as_array) {
        for edge in edges {
            let Some(eo) = edge.as_object() else {
                continue;
            };
            if let (Some(s), Some(t)) = (
                eo.get("from").and_then(Value::as_str),
                eo.get("to").and_then(Value::as_str),
            ) {
                if nodes.contains_key(s) && forward.contains_key(t) {
                    forward
                        .entry(s.to_string())
                        .or_default()
                        .push(t.to_string());
                }
            }
        }
    }

    let mut start: Option<String> = nodes
        .iter()
        .find(|(_, node)| node.get("kind").and_then(Value::as_str) == Some("start"))
        .map(|(nid, _)| nid.clone());
    if start.is_none() {
        let targets: HashSet<&str> = forward
            .values()
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();
        start = nodes
            .keys()
            .find(|nid| !targets.contains(nid.as_str()))
            .cloned();
    }
    let mut current = start;
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(cur) = current {
        if !seen.insert(cur.clone()) {
            break;
        }
        let Some(node) = nodes.get(&cur) else {
            break;
        };
        let ntype = node.get("type").and_then(Value::as_str).unwrap_or("");
        if ntype == "role" || ntype == "subflow" {
            return Some(node.clone());
        }
        current = forward.get(&cur).and_then(|outs| outs.first()).cloned();
    }
    None
}

pub fn initial_phase_for_flow(defn: &Value) -> &'static str {
    let Some(node) = first_executed_role(defn) else {
        return "working";
    };
    if node.get("role").and_then(Value::as_str) == Some("planner") {
        return "planning";
    }
    if resolve_node_runtime_param(&node, "emits").as_str() == Some("user") {
        return "reviewing";
    }
    "working"
}

pub fn chat_projection_for_flow(definition: &Value) -> &'static str {
    let mut roles: HashSet<String> = HashSet::new();
    fn collect(graph: &Value, depth: usize, roles: &mut HashSet<String>) {
        if depth > MAX_SUBFLOW_DEPTH {
            return;
        }
        let Some(nodes) = graph
            .as_object()
            .and_then(|o| o.get("nodes"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for node in nodes {
            let Some(no) = node.as_object() else {
                continue;
            };
            if no.get("type").and_then(Value::as_str) == Some("role") {
                roles.insert(
                    no.get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
            }
            if let Some(child) = no
                .get("params")
                .and_then(Value::as_object)
                .and_then(|p| p.get("definition"))
            {
                if child.is_object() {
                    collect(child, depth + 1, roles);
                }
            }
        }
    }
    collect(definition, 0, &mut roles);
    if roles.contains("virtual_user") {
        return "autopilot";
    }
    if roles.contains("planner") || roles.contains("critic") || roles.contains("reviewer") {
        return "critic";
    }
    "flow"
}

// ── Definition inspection & preparation (definition_inspection) ──────

pub fn inspect_definition(definition: &Value, include_plan: bool) -> Value {
    let verdict = validate_definition(definition, 0, &BTreeSet::new());
    let ok = verdict.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let errors = verdict.get("errors").cloned().unwrap_or_else(|| json!([]));
    let warnings = verdict
        .get("warnings")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let diagnostics = verdict
        .get("diagnostics")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let node_count = definition
        .as_object()
        .and_then(|o| o.get("nodes"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let edge_count = definition
        .as_object()
        .and_then(|o| o.get("edges"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    let mut result = Map::new();
    result.insert("format".into(), json!(INSPECTION_FORMAT));
    result.insert("ok".into(), json!(ok));
    result.insert("errors".into(), errors);
    result.insert("warnings".into(), warnings);
    result.insert("diagnostics".into(), diagnostics);
    result.insert(
        "contract".into(),
        json!({
            "schema": SCHEMA_ID,
            "projection": chat_projection_for_flow(definition),
            "initialPhase": initial_phase_for_flow(definition),
            "nodes": node_count,
            "edges": edge_count,
        }),
    );
    if include_plan {
        result.insert("plan".into(), compile_plan(definition));
    }
    Value::Object(result)
}

pub fn prepare_definition(definition: &Value, include_plan: bool) -> (Option<Value>, Value) {
    let inspection = inspect_definition(definition, include_plan);
    let canonical = if inspection.get("ok").and_then(Value::as_bool) == Some(true) {
        Some(canonicalize_definition_field_values(definition))
    } else {
        None
    };
    (canonical, inspection)
}

// ── Standalone subflow contract helpers (_subflow_contract) ──────────

pub fn validate_subflow_node_header(
    where_label: &str,
    params: &Map<String, Value>,
    depth: usize,
    seen_refs: &BTreeSet<String>,
    path: &str,
) -> Value {
    let mut errors: Vec<Diagnostic> = Vec::new();
    let params_path = if path.is_empty() {
        "/params".to_string()
    } else {
        format!("{path}/params")
    };

    if let Some(emits) = params.get("emits").filter(|v| !v.is_null()) {
        if !emits.as_str().is_some_and(|s| VALID_EMITS.contains(&s)) {
            let mut valid: Vec<String> = VALID_EMITS.iter().map(|s| (*s).to_string()).collect();
            valid.sort();
            errors.push(Diagnostic::error(
                "subflow.emits.invalid",
                json_pointer_path(&params_path, &["emits"]),
                format!(
                    "{where_label} invalid emits {} (expected one of {})",
                    py_repr(emits),
                    crate::specs::py_str_list_repr(&valid)
                ),
            ));
        }
    }

    if let Some(scope) = params.get("scope").filter(|v| !v.is_null()) {
        if !scope.as_str().is_some_and(|s| VALID_SCOPES.contains(&s)) {
            let mut valid: Vec<String> = VALID_SCOPES.iter().map(|s| (*s).to_string()).collect();
            valid.sort();
            errors.push(Diagnostic::error(
                "subflow.scope.invalid",
                json_pointer_path(&params_path, &["scope"]),
                format!(
                    "{where_label} invalid scope {} (expected one of {})",
                    py_repr(scope),
                    crate::specs::py_str_list_repr(&valid)
                ),
            ));
        }
    }

    let child = params.get("definition").filter(|v| !v.is_null());
    let ref_val = params.get("ref").filter(|v| !v.is_null());
    let mut validate_child = false;
    let child_depth = depth + 1;

    if child.is_none() && ref_val.is_none() {
        errors.push(Diagnostic::error(
            "subflow.source.required",
            params_path.clone(),
            format!(
                "{where_label} subflow needs params.definition (embedded) or params.ref (stored id)"
            ),
        ));
    } else if child.is_some() && ref_val.is_some() {
        errors.push(Diagnostic::error(
            "subflow.source.ambiguous",
            params_path.clone(),
            format!("{where_label} subflow cannot specify both params.definition and params.ref"),
        ));
    } else if let Some(rv) = ref_val {
        match rv.as_str() {
            Some(rs) if !rs.is_empty() => {
                if seen_refs.contains(rs) {
                    errors.push(Diagnostic::error(
                        "subflow.ref.recursive",
                        json_pointer_path(&params_path, &["ref"]),
                        format!(
                            "{where_label} subflow ref {} is recursive (references an ancestor flow)",
                            py_repr(rv)
                        ),
                    ));
                }
            }
            _ => {
                errors.push(Diagnostic::error(
                    "subflow.ref.required",
                    json_pointer_path(&params_path, &["ref"]),
                    format!("{where_label} subflow ref must be a non-empty string"),
                ));
            }
        }
    } else if child_depth > MAX_SUBFLOW_DEPTH {
        errors.push(Diagnostic::error(
            "subflow.depth.exceeded",
            json_pointer_path(&params_path, &["definition"]),
            format!(
                "{where_label} subflow nesting exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})"
            ),
        ));
    } else {
        validate_child = true;
    }

    json!({
        "errors": errors.iter().map(Diagnostic::to_value).collect::<Vec<_>>(),
        "validate_child": validate_child,
        "child_depth": child_depth,
        "message_prefix": format!("{where_label} subflow: "),
        "path_prefix": json_pointer_path(&params_path, &["definition"]),
    })
}

pub fn merge_nested_validation_verdict(
    verdict: &Value,
    message_prefix: &str,
    path_prefix: &str,
    fallback_code_prefix: &str,
) -> Value {
    let mut error_issues: Vec<Value> = Vec::new();
    let mut warning_issues: Vec<Value> = Vec::new();
    let diagnostics = verdict.get("diagnostics").and_then(Value::as_array);
    if let Some(diags) = diagnostics {
        let mut saw_error = false;
        let mut saw_warning = false;
        for issue in diags {
            let Some(obj) = issue.as_object() else {
                continue;
            };
            let severity = obj.get("severity").and_then(Value::as_str).unwrap_or("");
            let code = obj.get("code").and_then(Value::as_str).unwrap_or("");
            let msg = obj.get("message").and_then(Value::as_str).unwrap_or("");
            let child_path = obj.get("path").and_then(Value::as_str).unwrap_or("");
            let full_path = crate::specs::join_json_pointer(path_prefix, child_path);
            let full_msg = format!("{message_prefix}{msg}");
            if severity == "error" {
                saw_error = true;
                error_issues.push(json!({
                    "code": if code.is_empty() { format!("{fallback_code_prefix}.error") } else { code.to_string() },
                    "severity": "error",
                    "path": full_path,
                    "message": full_msg,
                }));
            } else if severity == "warning" {
                saw_warning = true;
                warning_issues.push(json!({
                    "code": if code.is_empty() { format!("{fallback_code_prefix}.warning") } else { code.to_string() },
                    "severity": "warning",
                    "path": full_path,
                    "message": full_msg,
                }));
            }
        }
        if !saw_error {
            if let Some(errs) = verdict.get("errors").and_then(Value::as_array) {
                for err in errs {
                    let msg = err.as_str().unwrap_or("");
                    error_issues.push(json!({
                        "code": format!("{fallback_code_prefix}.error"),
                        "severity": "error",
                        "path": path_prefix,
                        "message": format!("{message_prefix}{msg}"),
                    }));
                }
            }
        }
        if !saw_warning {
            if let Some(warns) = verdict.get("warnings").and_then(Value::as_array) {
                for warn in warns {
                    let msg = warn.as_str().unwrap_or("");
                    warning_issues.push(json!({
                        "code": format!("{fallback_code_prefix}.warning"),
                        "severity": "warning",
                        "path": path_prefix,
                        "message": format!("{message_prefix}{msg}"),
                    }));
                }
            }
        }
    } else {
        if let Some(errs) = verdict.get("errors").and_then(Value::as_array) {
            for err in errs {
                let msg = err.as_str().unwrap_or("");
                error_issues.push(json!({
                    "code": format!("{fallback_code_prefix}.error"),
                    "severity": "error",
                    "path": path_prefix,
                    "message": format!("{message_prefix}{msg}"),
                }));
            }
        }
        if let Some(warns) = verdict.get("warnings").and_then(Value::as_array) {
            for warn in warns {
                let msg = warn.as_str().unwrap_or("");
                warning_issues.push(json!({
                    "code": format!("{fallback_code_prefix}.warning"),
                    "severity": "warning",
                    "path": path_prefix,
                    "message": format!("{message_prefix}{msg}"),
                }));
            }
        }
    }
    json!({
        "errors": error_issues,
        "warnings": warning_issues,
    })
}
