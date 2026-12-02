#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/code_structure_metrics.py`.

use crate::error::{RpcError, RpcResult};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

const TEXT_SUFFIXES: &[&str] = &[
    ".py", ".js", ".mjs", ".ts", ".json", ".yaml", ".yml", ".toml", ".cfg", ".ini", ".sh", ".html",
    ".md", ".txt", ".rs",
];
const GRAPH_ROOTS: &[&str] = &["lib", "routes"];
const EXTERNAL_HOOK_PREFIXES: &[&str] = &["pytest_"];
const REPORT_ROWS: usize = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportSpec {
    pub is_import: bool,
    pub module: Option<String>,
    pub level: usize,
    pub names: Vec<String>,
}

fn identifier_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("valid identifier regex"))
}

fn qualified_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[A-Za-z_][A-Za-z0-9_]*(?:[./][A-Za-z_][A-Za-z0-9_]*)+")
            .expect("valid qualified regex")
    })
}

pub(crate) fn module_name_of(path: &str) -> String {
    let trimmed = if let Some(stem) = path.strip_suffix(".py") {
        stem
    } else {
        let chars: Vec<char> = path.chars().collect();
        let end = chars.len().saturating_sub(3);
        let s: String = chars[..end].iter().collect();
        return module_name_from_stem(&s);
    };
    module_name_from_stem(trimmed)
}

fn module_name_from_stem(stem: &str) -> String {
    let mut parts: Vec<&str> = stem.split('/').collect();
    if parts.last() == Some(&"__init__") {
        parts.pop();
    }
    parts.join(".")
}

pub(crate) fn parse_import_spec(value: &Value) -> RpcResult<ImportSpec> {
    let obj = value
        .as_object()
        .ok_or_else(|| RpcError::type_error("import spec must be an object"))?;
    let is_import = obj
        .get("is_import")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let module = obj
        .get("module")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let level = obj.get("level").and_then(Value::as_u64).unwrap_or(0) as usize;
    let names = obj
        .get("names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(ImportSpec {
        is_import,
        module,
        level,
        names,
    })
}

pub(crate) fn resolve_import(
    spec: &ImportSpec,
    module: &str,
    is_package: bool,
    modules: &HashSet<String>,
) -> Vec<String> {
    let targets: Vec<String> = if spec.is_import {
        spec.names.clone()
    } else {
        let prefix = if spec.level > 0 {
            let mut base: Vec<&str> = module.split('.').collect();
            if !is_package && !base.is_empty() {
                base.pop();
            }
            if spec.level > 1 {
                let drop = spec.level - 1;
                let keep = base.len().saturating_sub(drop);
                base.truncate(keep);
            }
            if let Some(m) = spec.module.as_deref() {
                if !m.is_empty() {
                    base.push(m);
                }
            }
            base.join(".")
        } else {
            spec.module.clone().unwrap_or_default()
        };
        let submodules: Vec<String> = spec
            .names
            .iter()
            .map(|name| format!("{prefix}.{name}"))
            .collect();
        let named_only_submodules = submodules.iter().all(|name| modules.contains(name));
        if named_only_submodules {
            submodules
        } else {
            let mut combined = Vec::with_capacity(submodules.len() + 1);
            combined.push(prefix);
            combined.extend(submodules);
            combined
        }
    };

    let mut resolved = Vec::new();
    for mut target in targets {
        while !target.is_empty() && !modules.contains(&target) {
            target = match target.rsplit_once('.') {
                Some((head, _)) => head.to_string(),
                None => String::new(),
            };
        }
        if !target.is_empty() {
            resolved.push(target);
        }
    }
    resolved
}

pub(crate) fn build_eager_graph(
    files: &BTreeMap<String, Vec<ImportSpec>>,
) -> BTreeMap<String, BTreeSet<String>> {
    let modules: HashSet<String> = files.keys().map(|n| module_name_of(n)).collect();
    let mut eager: BTreeMap<String, BTreeSet<String>> = modules
        .iter()
        .map(|m| (m.clone(), BTreeSet::new()))
        .collect();
    for (name, imports) in files {
        let module = module_name_of(name);
        let is_package = name.ends_with("__init__.py");
        for spec in imports {
            for target in resolve_import(spec, &module, is_package, &modules) {
                if target != module {
                    if let Some(edges) = eager.get_mut(&module) {
                        edges.insert(target);
                    }
                }
            }
        }
    }
    eager
}

pub(crate) fn tarjan_sccs(graph: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut low: HashMap<String, usize> = HashMap::new();
    let mut on_stack: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = Vec::new();
    let mut result: Vec<Vec<String>> = Vec::new();
    let mut counter: usize = 0;

    for start in graph.keys() {
        if index.contains_key(start) {
            continue;
        }
        let start_children: Vec<String> = graph
            .get(start)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let mut work: Vec<(String, Vec<String>, usize)> = vec![(start.clone(), start_children, 0)];
        index.insert(start.clone(), counter);
        low.insert(start.clone(), counter);
        counter += 1;
        stack.push(start.clone());
        on_stack.insert(start.clone());

        while !work.is_empty() {
            let mut push_next: Option<(String, Vec<String>, usize)> = None;
            let node_name = {
                let (node, children, pos) = work.last_mut().expect("non-empty tarjan stack");
                let node_name = node.clone();
                while *pos < children.len() {
                    let child = children[*pos].clone();
                    *pos += 1;
                    if !index.contains_key(&child) {
                        index.insert(child.clone(), counter);
                        low.insert(child.clone(), counter);
                        counter += 1;
                        stack.push(child.clone());
                        on_stack.insert(child.clone());
                        let next_children: Vec<String> = graph
                            .get(&child)
                            .map(|s| s.iter().cloned().collect())
                            .unwrap_or_default();
                        push_next = Some((child, next_children, 0));
                        break;
                    } else if on_stack.contains(&child) {
                        let child_idx = index[&child];
                        if let Some(node_low) = low.get_mut(&node_name) {
                            if child_idx < *node_low {
                                *node_low = child_idx;
                            }
                        }
                    }
                }
                node_name
            };
            if let Some(next_frame) = push_next {
                work.push(next_frame);
                continue;
            }
            work.pop();
            let node_low = low[&node_name];
            if let Some((parent_name, _, _)) = work.last() {
                if let Some(parent_low) = low.get_mut(parent_name) {
                    if node_low < *parent_low {
                        *parent_low = node_low;
                    }
                }
            }
            if node_low == index[&node_name] {
                let mut component: Vec<String> = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack.remove(&member);
                    let done = member == node_name;
                    component.push(member);
                    if done {
                        break;
                    }
                }
                if component.len() > 1 {
                    component.sort();
                    result.push(component);
                }
            }
        }
    }

    result.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    result
}

fn parse_files_import_map(value: &Value) -> RpcResult<BTreeMap<String, Vec<ImportSpec>>> {
    let obj = value
        .as_object()
        .ok_or_else(|| RpcError::type_error("files must be an object"))?;
    let mut out = BTreeMap::new();
    for (name, specs_val) in obj {
        let arr = specs_val
            .as_array()
            .ok_or_else(|| RpcError::type_error("file import list must be an array"))?;
        let mut specs = Vec::with_capacity(arr.len());
        for item in arr {
            specs.push(parse_import_spec(item)?);
        }
        out.insert(name.clone(), specs);
    }
    Ok(out)
}

fn parse_graph(value: &Value) -> RpcResult<BTreeMap<String, BTreeSet<String>>> {
    let obj = value
        .as_object()
        .ok_or_else(|| RpcError::type_error("graph must be an object"))?;
    let mut out = BTreeMap::new();
    for (node, deps_val) in obj {
        let arr = deps_val
            .as_array()
            .ok_or_else(|| RpcError::type_error("graph adjacency list must be an array"))?;
        let mut deps = BTreeSet::new();
        for dep in arr {
            if let Some(s) = dep.as_str() {
                deps.insert(s.to_string());
            }
        }
        out.insert(node.clone(), deps);
    }
    Ok(out)
}

fn is_graph_root(path: &str) -> bool {
    let top = path.split('/').next().unwrap_or("");
    GRAPH_ROOTS.contains(&top)
}

fn is_text_path(name: &str) -> bool {
    let p = Path::new(name);
    if p.file_name().and_then(|f| f.to_str()) == Some("Makefile") {
        return true;
    }
    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
        let dot_ext = format!(".{ext}");
        return TEXT_SUFFIXES.contains(&dot_ext.as_str());
    }
    false
}

fn counter_to_sorted_map(counts: &HashMap<String, usize>, order: &[String]) -> Map<String, Value> {
    let mut order_idx: HashMap<&str, usize> = HashMap::new();
    for (idx, key) in order.iter().enumerate() {
        order_idx.entry(key.as_str()).or_insert(idx);
    }
    let mut items: Vec<(&String, &usize)> = counts.iter().collect();
    items.sort_by(|(ka, va), (kb, vb)| {
        vb.cmp(va).then_with(|| {
            let ia = order_idx.get(ka.as_str()).copied().unwrap_or(usize::MAX);
            let ib = order_idx.get(kb.as_str()).copied().unwrap_or(usize::MAX);
            ia.cmp(&ib).then_with(|| ka.cmp(kb))
        })
    });
    let mut out = Map::new();
    for (k, v) in items {
        out.insert(k.clone(), json!(v));
    }
    out
}

fn op_measure(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("measure requires 'root'"))?;
    let root = Path::new(root_str);

    let names: Vec<String> = payload
        .get("names")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("measure requires 'names'"))?
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();

    let py_locs_obj = payload
        .get("py_locs")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("measure requires 'py_locs'"))?;
    let py_asts_obj = payload
        .get("py_asts")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("measure requires 'py_asts'"))?;

    let mut by_package: HashMap<String, usize> = HashMap::new();
    let mut by_package_order: Vec<String> = Vec::new();
    let mut by_lib_package: HashMap<String, usize> = HashMap::new();
    let mut by_lib_order: Vec<String> = Vec::new();
    let mut module_sizes: Vec<(usize, String)> = Vec::new();

    for (name, loc_val) in py_locs_obj {
        let lines = loc_val.as_u64().unwrap_or(0) as usize;
        let parts: Vec<&str> = name.split('/').collect();
        let pkg = if parts.len() > 1 {
            parts[0].to_string()
        } else {
            "<root>".to_string()
        };
        if !by_package.contains_key(&pkg) {
            by_package_order.push(pkg.clone());
        }
        *by_package.entry(pkg).or_insert(0) += lines;

        if parts[0] == "lib" {
            let lib_pkg = if parts.len() > 2 {
                parts[1].to_string()
            } else {
                "<lib root files>".to_string()
            };
            if !by_lib_package.contains_key(&lib_pkg) {
                by_lib_order.push(lib_pkg.clone());
            }
            *by_lib_package.entry(lib_pkg).or_insert(0) += lines;
        }
        if parts[0] != "tests" {
            module_sizes.push((lines, name.clone()));
        }
    }

    let mut functions: Vec<(usize, String)> = Vec::new();
    let mut fingerprints: HashMap<String, Vec<String>> = HashMap::new();
    let mut private_helpers: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut toplevel_functions: Vec<(String, String, i64)> = Vec::new();
    let mut modules: HashSet<String> = HashSet::new();
    let mut graph_modules: BTreeMap<String, String> = BTreeMap::new();
    let mut all_imports_map: Vec<(String, Vec<ImportSpec>)> = Vec::new();
    let mut graph_eager_files: BTreeMap<String, Vec<ImportSpec>> = BTreeMap::new();

    for (name, ast_val) in py_asts_obj {
        let ast_obj = ast_val
            .as_object()
            .ok_or_else(|| RpcError::type_error("py_asts entry must be an object"))?;
        let module = module_name_of(name);
        modules.insert(module.clone());
        let in_graph = is_graph_root(name);
        if in_graph {
            graph_modules.insert(module, name.clone());
        }

        let production = !name.starts_with("tests/") && !name.contains("/tests/");
        if let Some(defs_arr) = ast_obj.get("all_defs").and_then(Value::as_array) {
            for item in defs_arr {
                if let Some(row) = item.as_array() {
                    if row.len() >= 4 && production {
                        let dotted = row[0].as_str().unwrap_or("");
                        let lineno = row[1].as_u64().unwrap_or(0) as usize;
                        let end_lineno = row[2].as_u64().map_or(lineno, |v| v as usize);
                        let lines = end_lineno.saturating_sub(lineno) + 1;
                        let qualified_fn = format!("{name}:{dotted}");
                        functions.push((lines, qualified_fn.clone()));
                        if in_graph {
                            if let Some(fp) = row[3].as_str() {
                                if !fp.is_empty() {
                                    fingerprints
                                        .entry(fp.to_string())
                                        .or_default()
                                        .push(qualified_fn);
                                }
                            }
                        }
                    }
                }
            }
        }

        if in_graph {
            if let Some(bdefs) = ast_obj.get("body_defs").and_then(Value::as_array) {
                for item in bdefs {
                    if let Some(row) = item.as_array() {
                        if row.len() >= 3 {
                            let fn_name = row[0].as_str().unwrap_or("");
                            let lineno = row[1].as_i64().unwrap_or(0);
                            let has_dec = row[2].as_bool().unwrap_or(false);
                            if fn_name.starts_with('_') && !fn_name.starts_with("__") {
                                private_helpers
                                    .entry(fn_name.to_string())
                                    .or_default()
                                    .insert(name.clone());
                            }
                            if !has_dec {
                                toplevel_functions.push((
                                    name.clone(),
                                    fn_name.to_string(),
                                    lineno,
                                ));
                            }
                        }
                    }
                }
            }
            let eager_arr = ast_obj
                .get("eager_imports")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(parse_import_spec)
                        .collect::<RpcResult<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            graph_eager_files.insert(name.clone(), eager_arr);
        }

        let all_arr = ast_obj
            .get("all_imports")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(parse_import_spec)
                    .collect::<RpcResult<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        all_imports_map.push((name.clone(), all_arr));
    }

    let mut imported_by: HashMap<String, HashSet<String>> = HashMap::new();
    for (name, imports) in &all_imports_map {
        let module = module_name_of(name);
        let is_package = name.ends_with("__init__.py");
        for spec in imports {
            for target in resolve_import(spec, &module, is_package, &modules) {
                if target != module {
                    imported_by.entry(target).or_default().insert(name.clone());
                }
            }
        }
    }

    let cycles = tarjan_sccs(&build_eager_graph(&graph_eager_files));

    let id_re = identifier_re();
    let qual_re = qualified_re();
    let mut tokens: HashMap<String, usize> = HashMap::new();
    let mut qualified: HashSet<String> = HashSet::new();
    for name in &names {
        if !is_text_path(name) {
            continue;
        }
        let Ok(text) = fs::read_to_string(root.join(name)) else {
            continue;
        };
        for m in id_re.find_iter(&text) {
            *tokens.entry(m.as_str().to_string()).or_insert(0) += 1;
        }
        let mut seen_refs: HashSet<&str> = HashSet::new();
        for m in qual_re.find_iter(&text) {
            let reference = m.as_str();
            if !seen_refs.insert(reference) {
                continue;
            }
            for (cut, _) in reference.match_indices(['.', '/']) {
                qualified.insert(reference[..cut].to_string());
            }
            qualified.insert(reference.to_string());
        }
    }

    let mut dead_modules: Vec<String> = Vec::new();
    for (module, path) in &graph_modules {
        if path.ends_with("__init__.py") || imported_by.get(module).is_some_and(|s| !s.is_empty()) {
            continue;
        }
        let leaf = module.rsplit_once('.').map_or(module.as_str(), |(_, l)| l);
        let path_stem = path.strip_suffix(".py").unwrap_or(path);
        if qualified.contains(module) || qualified.contains(path) || qualified.contains(path_stem) {
            continue;
        }
        if leaf == "__main__" || leaf == "conftest" {
            continue;
        }
        dead_modules.push(path.clone());
    }

    let mut dead_functions: Vec<String> = toplevel_functions
        .iter()
        .filter(|(_, fn_name, _)| {
            tokens.get(fn_name).copied().unwrap_or(0) == 1
                && !fn_name.starts_with("__")
                && !EXTERNAL_HOOK_PREFIXES
                    .iter()
                    .any(|prefix| fn_name.starts_with(prefix))
        })
        .map(|(path, fn_name, line)| format!("{path}:{line}:{fn_name}"))
        .collect();
    dead_functions.sort();

    let mut duplicates: Vec<Vec<String>> = fingerprints
        .into_values()
        .filter_map(|vals| {
            let distinct_files: HashSet<&str> = vals
                .iter()
                .map(|p| p.split(':').next().unwrap_or(""))
                .collect();
            if distinct_files.len() > 1 {
                let unique: BTreeSet<String> = vals.into_iter().collect();
                Some(unique.into_iter().collect())
            } else {
                None
            }
        })
        .collect();
    duplicates.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut helper_clusters: Vec<(String, Vec<String>)> = private_helpers
        .into_iter()
        .filter(|(_, paths)| paths.len() >= 3)
        .map(|(name, paths)| (name, paths.into_iter().collect()))
        .collect();
    helper_clusters.sort_by(|(na, pa), (nb, pb)| pb.len().cmp(&pa.len()).then_with(|| na.cmp(nb)));

    module_sizes.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    functions.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let python_loc_total: usize = by_package.values().sum();
    let import_cycle_modules: usize = cycles.iter().map(Vec::len).sum();

    let largest_modules: Vec<Value> = module_sizes
        .into_iter()
        .take(REPORT_ROWS)
        .map(|(n, p)| json!({"path": p, "loc": n}))
        .collect();
    let largest_functions: Vec<Value> = functions
        .into_iter()
        .take(REPORT_ROWS)
        .map(|(n, f)| json!({"function": f, "lines": n}))
        .collect();
    let duplicate_helper_names: Vec<Value> = helper_clusters
        .into_iter()
        .map(|(n, p)| json!({"name": n, "modules": p}))
        .collect();

    Ok(json!({
        "python_files": py_locs_obj.len(),
        "python_loc_total": python_loc_total,
        "python_loc_by_package": Value::Object(counter_to_sorted_map(&by_package, &by_package_order)),
        "lib_loc_by_package": Value::Object(counter_to_sorted_map(&by_lib_package, &by_lib_order)),
        "largest_modules": largest_modules,
        "largest_functions": largest_functions,
        "import_cycles": cycles,
        "import_cycle_modules": import_cycle_modules,
        "duplicate_function_bodies": duplicates,
        "duplicate_helper_names": duplicate_helper_names,
        "dead_module_candidates": dead_modules,
        "dead_function_candidates": dead_functions,
    }))
}

fn format_summary(report: &Value) -> RpcResult<String> {
    let obj = report
        .as_object()
        .ok_or_else(|| RpcError::type_error("report must be an object"))?;
    let py_files = obj.get("python_files").and_then(Value::as_u64).unwrap_or(0);
    let loc_total = obj
        .get("python_loc_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut out: Vec<String> = vec![
        format!("Python files: {py_files}; non-blank LOC: {loc_total}"),
        String::new(),
        "LOC by top-level package:".to_string(),
    ];
    if let Some(pkg) = obj.get("python_loc_by_package").and_then(Value::as_object) {
        for (k, v) in pkg {
            out.push(format!("  {k}: {}", v.as_u64().unwrap_or(0)));
        }
    }
    out.push(String::new());
    out.push("lib/ LOC by package (top):".to_string());
    if let Some(lib_pkg) = obj.get("lib_loc_by_package").and_then(Value::as_object) {
        for (k, v) in lib_pkg.iter().take(REPORT_ROWS) {
            out.push(format!("  {k}: {}", v.as_u64().unwrap_or(0)));
        }
    }
    out.push(String::new());
    out.push("Largest modules:".to_string());
    if let Some(mods) = obj.get("largest_modules").and_then(Value::as_array) {
        for row in mods {
            let loc = row.get("loc").and_then(Value::as_u64).unwrap_or(0);
            let path = row.get("path").and_then(Value::as_str).unwrap_or("");
            out.push(format!("  {loc:6} {path}"));
        }
    }
    out.push(String::new());
    out.push("Largest functions:".to_string());
    if let Some(fns) = obj.get("largest_functions").and_then(Value::as_array) {
        for row in fns {
            let lines = row.get("lines").and_then(Value::as_u64).unwrap_or(0);
            let func = row.get("function").and_then(Value::as_str).unwrap_or("");
            out.push(format!("  {lines:6} {func}"));
        }
    }

    let cycles = obj
        .get("import_cycles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cycle_mods = obj
        .get("import_cycle_modules")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    out.push(String::new());
    out.push(format!(
        "Module-level import cycles (lib/routes): {} covering {cycle_mods} modules",
        cycles.len()
    ));
    for c in &cycles {
        if let Some(arr) = c.as_array() {
            let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            let head = names
                .iter()
                .take(8)
                .copied()
                .collect::<Vec<_>>()
                .join(" -> ");
            let suffix = if names.len() > 8 { " ..." } else { "" };
            out.push(format!("  [{}] {head}{suffix}", names.len()));
        }
    }

    let dups = obj
        .get("duplicate_function_bodies")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.push(String::new());
    out.push(format!(
        "Duplicate function bodies across modules: {} groups",
        dups.len()
    ));
    for g in dups.iter().take(REPORT_ROWS) {
        if let Some(arr) = g.as_array() {
            let joined = arr
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!("  {joined}"));
        }
    }

    let helpers = obj
        .get("duplicate_helper_names")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.push(String::new());
    out.push(format!(
        "Private helper names defined in >=3 modules: {}",
        helpers.len()
    ));
    for row in helpers.iter().take(REPORT_ROWS) {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let count = row
            .get("modules")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        out.push(format!("  {name}: {count}"));
    }

    let dead_mods = obj
        .get("dead_module_candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.push(String::new());
    out.push(format!("Dead module candidates: {}", dead_mods.len()));
    for p in &dead_mods {
        if let Some(s) = p.as_str() {
            out.push(format!("  {s}"));
        }
    }

    let dead_fns = obj
        .get("dead_function_candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    out.push(String::new());
    out.push(format!(
        "Dead top-level function candidates: {}",
        dead_fns.len()
    ));
    for p in &dead_fns {
        if let Some(s) = p.as_str() {
            out.push(format!("  {s}"));
        }
    }
    Ok(out.join("\n"))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "module_name" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("module_name requires 'path'"))?;
            Ok(Value::String(module_name_of(path)))
        }
        "resolve" => {
            let node_val = payload
                .get("node")
                .ok_or_else(|| RpcError::value_error("resolve requires 'node'"))?;
            let spec = parse_import_spec(node_val)?;
            let module = payload
                .get("module")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("resolve requires 'module'"))?;
            let is_package = payload
                .get("is_package")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let modules: HashSet<String> = payload
                .get("modules")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("resolve requires 'modules'"))?
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            Ok(json!(resolve_import(&spec, module, is_package, &modules)))
        }
        "sccs" => {
            let graph_val = payload
                .get("graph")
                .ok_or_else(|| RpcError::value_error("sccs requires 'graph'"))?;
            let graph = parse_graph(graph_val)?;
            Ok(json!(tarjan_sccs(&graph)))
        }
        "eager_graph" => {
            let files_val = payload
                .get("files")
                .ok_or_else(|| RpcError::value_error("eager_graph requires 'files'"))?;
            let files = parse_files_import_map(files_val)?;
            let eager = build_eager_graph(&files);
            let mut out = Map::new();
            for (k, v) in eager {
                out.insert(k, json!(v.into_iter().collect::<Vec<_>>()));
            }
            Ok(Value::Object(out))
        }
        "import_cycles" => {
            let files_val = payload
                .get("files")
                .ok_or_else(|| RpcError::value_error("import_cycles requires 'files'"))?;
            let files = parse_files_import_map(files_val)?;
            let eager = build_eager_graph(&files);
            Ok(json!(tarjan_sccs(&eager)))
        }
        "measure" => op_measure(payload),
        "summary" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("summary requires 'report'"))?;
            Ok(Value::String(format_summary(report)?))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.code_structure_metrics op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_name_handles_packages_and_leaves() {
        assert_eq!(module_name_of("lib/a/b.py"), "lib.a.b");
        assert_eq!(module_name_of("lib/a/__init__.py"), "lib.a");
        assert_eq!(module_name_of("server.py"), "server");
    }

    #[test]
    fn resolve_handles_relative_and_submodule_only_imports() {
        let modules: HashSet<String> =
            ["lib", "lib.pkg", "lib.pkg.sub", "lib.pkg.other", "lib.peer"]
                .into_iter()
                .map(String::from)
                .collect();

        let from_sub = ImportSpec {
            is_import: false,
            module: Some("lib.pkg".to_string()),
            level: 0,
            names: vec!["sub".to_string()],
        };
        assert_eq!(
            resolve_import(&from_sub, "lib.peer", false, &modules),
            vec!["lib.pkg.sub"]
        );

        let from_symbol = ImportSpec {
            is_import: false,
            module: Some("lib.pkg".to_string()),
            level: 0,
            names: vec!["SOME_CONST".to_string()],
        };
        assert_eq!(
            resolve_import(&from_symbol, "lib.peer", false, &modules),
            vec!["lib.pkg", "lib.pkg"]
        );

        let rel_level2 = ImportSpec {
            is_import: false,
            module: Some("peer".to_string()),
            level: 2,
            names: vec!["fn_x".to_string()],
        };
        assert_eq!(
            resolve_import(&rel_level2, "lib.pkg.sub", false, &modules),
            vec!["lib.peer", "lib.peer"]
        );
    }

    #[test]
    fn tarjan_sccs_finds_sorted_cycles_and_ignores_singletons() {
        let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        graph.insert(
            "lib.a".into(),
            ["lib.b"].into_iter().map(String::from).collect(),
        );
        graph.insert(
            "lib.b".into(),
            ["lib.a"].into_iter().map(String::from).collect(),
        );
        graph.insert(
            "lib.c".into(),
            ["lib.d"].into_iter().map(String::from).collect(),
        );
        graph.insert("lib.d".into(), BTreeSet::new());
        graph.insert(
            "lib.x".into(),
            ["lib.y"].into_iter().map(String::from).collect(),
        );
        graph.insert(
            "lib.y".into(),
            ["lib.z"].into_iter().map(String::from).collect(),
        );
        graph.insert(
            "lib.z".into(),
            ["lib.x"].into_iter().map(String::from).collect(),
        );

        let sccs = tarjan_sccs(&graph);
        assert_eq!(
            sccs,
            vec![vec!["lib.x", "lib.y", "lib.z"], vec!["lib.a", "lib.b"],]
        );
    }

    #[test]
    fn dispatch_eager_graph_and_summary_round_trip() {
        let cycles = dispatch(
            "import_cycles",
            &json!({
                "files": {
                    "lib/a.py": [{"is_import": false, "module": "lib", "level": 0, "names": ["b"]}],
                    "lib/b.py": [{"is_import": true, "module": null, "level": 0, "names": ["lib.a"]}],
                    "lib/c.py": []
                }
            }),
        )
        .expect("import_cycles");
        assert_eq!(cycles, json!([["lib.a", "lib.b"]]));

        let text = dispatch(
            "summary",
            &json!({
                "report": {
                    "python_files": 3,
                    "python_loc_total": 100,
                    "python_loc_by_package": {"lib": 100},
                    "lib_loc_by_package": {"<lib root files>": 100},
                    "largest_modules": [{"path": "lib/a.py", "loc": 50}],
                    "largest_functions": [{"function": "lib/a.py:foo", "lines": 20}],
                    "import_cycles": [["lib.a", "lib.b"]],
                    "import_cycle_modules": 2,
                    "duplicate_function_bodies": [],
                    "duplicate_helper_names": [],
                    "dead_module_candidates": ["lib/c.py"],
                    "dead_function_candidates": ["lib/c.py:1:unused"]
                }
            }),
        )
        .expect("summary");
        let s = text.as_str().expect("string");
        assert!(s.contains("Python files: 3; non-blank LOC: 100"));
        assert!(s.contains("  [2] lib.a -> lib.b"));
        assert!(s.contains("  lib/c.py:1:unused"));
    }
}
