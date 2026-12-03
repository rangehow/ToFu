#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/check_architecture.py`.

use crate::error::{RpcError, RpcResult};
use crate::scripts::code_structure_metrics::{
    module_name_of, parse_import_spec, resolve_import, ImportSpec,
};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use walkdir::WalkDir;

const SOURCE_SUFFIXES: &[&str] = &[".py", ".js", ".ts"];
const EXCLUDED_DIRECTORIES: &[&str] = &["__pycache__", "node_modules"];
const GENERATED_REL_PATHS: &[&str] = &[
    "frontend/src/runtime/app-runtime.js",
    "frontend/src/api/conversation-sync.generated.ts",
];

const ROUTE_LLM_DISPATCH_IMPORT_NAMES: &[&str] = &[
    "astream",
    "async_dispatch_stream",
    "chat",
    "dispatch_chat",
    "dispatch_stream",
    "pick_key_for_model",
    "smart_chat",
    "stream_chat",
];
const ROUTE_LLM_READ_ONLY_IMPORT_NAMES: &[&str] = &["get_dispatcher", "reset_dispatcher"];

const SIDECAR_FORBIDDEN_IMPORTS: &[&str] = &[
    "lib.tasks_pkg",
    "lib.agent_core",
    "lib.orchestration",
    "routes",
];

const SIDECAR_SHARED_MODULES: &[&str] = &[
    "lib.paper.report_metadata",
    "lib.event_envelope",
    "lib.conversation_sync.settled_rows",
    "lib.conversation_sync.event_vocabulary",
    "lib.storage_contracts.errors",
    "lib.storage_contracts.json",
    "lib.storage_contracts.waits",
    "lib.storage_contracts.event_policy",
    "lib.storage_contracts.model_context_revision",
    "lib.storage_contracts.tool_errors",
    "lib.storage_contracts.generated_task_event_delivery_contract",
    "lib.storage_contracts.generated_task_event_delivery_profile",
    "lib.turn_trace_contract",
    "lib.tool_results.tool_round_identity",
    "lib.agent_core.output_settlement",
    "lib.agent_core.storage_errors",
    "lib.agent_core.storage_json",
    "lib.tool_results.tool_result_query_generated",
    "lib.agent_core.generated_task_event_delivery_contract",
    "lib.agent_core.generated_task_event_delivery_profile",
    "lib.orchestration.contract_schema",
    "lib.orchestration.definition_contract_registry",
    "lib.orchestration.definition_write_field_registry",
    "lib.orchestration.message_compat",
    "lib.orchestration.run_status",
    "lib.orchestration.visible_identity",
    "lib.orchestration.wire_formats",
];

const EXECUTION_LAYER_PREFIXES: &[&str] = &[
    "lib.tasks_pkg",
    "lib.agent_core",
    "lib.agent_loop",
    "lib.task_replay",
    "lib.swarm",
    "lib.durable_worker",
    "lib.goal_runs",
    "lib.agent_verdict",
];
const STORAGE_IMPORT_ROOTS: &[&str] = &["lib.storage"];
const STORAGE_IMPORT_EXCLUDED_PREFIXES: &[&str] = &["lib.storage.tofudb_migration"];
const STORAGE_LOAD_ROOTS: &[&str] = &["lib.storage"];

const LIB_INIT_MAX_LINES: usize = 339;
const LIB_INIT_MAX_ENV_READS: usize = 11;
const LIB_TOPLEVEL_MAX_FILES: usize = 110;

const FROZEN_IMPORT_CYCLES: &[&[&str]] = &[
    &[
        "lib.tasks_pkg.executor",
        "lib.tasks_pkg.handlers",
        "lib.tasks_pkg.handlers._adapter",
        "lib.tasks_pkg.handlers.browser",
        "lib.tasks_pkg.handlers.channels",
        "lib.tasks_pkg.handlers.code_exec",
        "lib.tasks_pkg.handlers.local_serve",
        "lib.tasks_pkg.handlers.mcp",
        "lib.tasks_pkg.handlers.memory",
        "lib.tasks_pkg.handlers.misc._agents",
        "lib.tasks_pkg.handlers.misc._brain",
        "lib.tasks_pkg.handlers.misc._human",
        "lib.tasks_pkg.handlers.motion_video",
        "lib.tasks_pkg.handlers.paper_build",
        "lib.tasks_pkg.handlers.paper_citations",
        "lib.tasks_pkg.handlers.paper_edits",
        "lib.tasks_pkg.handlers.paper_quality",
        "lib.tasks_pkg.handlers.poll",
        "lib.tasks_pkg.handlers.project",
        "lib.tasks_pkg.handlers.retained_agents",
        "lib.tasks_pkg.handlers.search._handlers",
        "lib.tasks_pkg.handlers.search._settings",
        "lib.tasks_pkg.handlers.skills",
        "lib.tasks_pkg.handlers.tool_effect_inspection",
        "lib.tasks_pkg.handlers.tool_gateway",
        "lib.tasks_pkg.handlers.tool_result_artifacts",
    ],
    &[
        "lib.optimizer.analyzer",
        "lib.optimizer.analyzer._audit",
        "lib.optimizer.analyzer._cache",
        "lib.optimizer.analyzer._domains",
        "lib.optimizer.analyzer._issues",
        "lib.optimizer.analyzer._logs",
        "lib.optimizer.analyzer._metrics",
        "lib.optimizer.analyzer._model",
        "lib.optimizer.analyzer._signals",
    ],
];

const PROJECT_REGISTRY_RECENT_OWNERS: &[&str] = &[
    "lib/project_mod/config.py",
    "lib/project_mod/__init__.py",
    "routes/api_v1/project.py",
    "healthcheck.py",
];
const PROJECT_REGISTRY_FOLDER_OWNERS: &[&str] = &[
    "lib/conversations/folders.py",
    "lib/router/project_lifecycle.py",
    "lib/router/registered_projects.py",
    "routes/api_v1/folders.py",
];

enum CompiledRegex {
    Standard(Regex),
    Fancy(Box<fancy_regex::Regex>),
}

impl CompiledRegex {
    fn compile(pattern: &str) -> Result<Self, String> {
        match Regex::new(pattern) {
            Ok(re) => Ok(Self::Standard(re)),
            Err(_) => fancy_regex::Regex::new(pattern)
                .map(|re| Self::Fancy(Box::new(re)))
                .map_err(|e| e.to_string()),
        }
    }

    fn find_first<'a>(&self, text: &'a str) -> Option<&'a str> {
        match self {
            Self::Standard(re) => re.find(text).map(|m| m.as_str()),
            Self::Fancy(re) => re.find(text).ok().flatten().map(|m| m.as_str()),
        }
    }

    fn count_matches(&self, text: &str) -> usize {
        match self {
            Self::Standard(re) => re.find_iter(text).count(),
            Self::Fancy(re) => re.find_iter(text).filter_map(Result::ok).count(),
        }
    }
}

pub(crate) fn py_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_list_repr(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| py_repr(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn canonical_or_lex(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_sort_key(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

fn has_suffix(path: &Path, suffixes: &[&str]) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let dot_ext = format!(".{ext}");
    suffixes.contains(&dot_ext.as_str())
}

fn has_suffix_set(path: &Path, suffixes: &HashSet<String>) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    suffixes.contains(&format!(".{ext}"))
}

fn generated_set(root: &Path) -> HashSet<PathBuf> {
    GENERATED_REL_PATHS
        .iter()
        .map(|rel| root.join(rel))
        .collect()
}

fn matches_prefix(module: &str, prefix: &str) -> bool {
    module == prefix
        || (module.len() > prefix.len()
            && module.starts_with(prefix)
            && module.as_bytes()[prefix.len()] == b'.')
}

fn is_execution_module(module: &str) -> bool {
    EXECUTION_LAYER_PREFIXES
        .iter()
        .any(|prefix| matches_prefix(module, prefix))
}

fn under_root(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok()
}

fn env_read_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"os\.environ|os\.getenv|\bgetenv\(").expect("valid env regex"))
}

fn project_registry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(get_recent_projects|owner_folders)\b").expect("valid registry regex")
    })
}

fn relative_contract_path(value: Option<&Value>, root: &Path, field: &str) -> RpcResult<PathBuf> {
    let Some(s) = value.and_then(Value::as_str) else {
        return Err(RpcError::value_error(format!(
            "{field} must be a non-empty repository-relative path"
        )));
    };
    if s.is_empty() || s.starts_with('/') || s.starts_with('\\') {
        return Err(RpcError::value_error(format!(
            "{field} must be a non-empty repository-relative path"
        )));
    }
    let rel = Path::new(s);
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(RpcError::value_error(format!(
            "{field} must not escape the repository"
        )));
    }
    Ok(root.join(rel))
}

fn op_authored_sources(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("authored_sources requires 'root'"))?;
    let root = Path::new(root_str);
    let generated = generated_set(root);
    let mut paths: Vec<PathBuf> = Vec::new();

    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && has_suffix(&path, SOURCE_SUFFIXES) {
                paths.push(path);
            }
        }
    }

    for sub in ["lib", "routes", "frontend/src"] {
        let source_root = root.join(sub);
        if !source_root.is_dir() {
            continue;
        }
        let walker = WalkDir::new(&source_root).into_iter().filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !name.starts_with('.') && !EXCLUDED_DIRECTORIES.contains(&name.as_ref());
            }
            true
        });
        for entry in walker.flatten() {
            if entry.file_type().is_dir() {
                continue;
            }
            let path = entry.into_path();
            if has_suffix(&path, SOURCE_SUFFIXES) && !generated.contains(&path) {
                paths.push(path);
            }
        }
    }

    paths.sort_by_key(|p| path_sort_key(p));
    Ok(json!(paths
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()))
}

fn op_load_frontend_architecture_contract(payload: &Value) -> RpcResult<Value> {
    let root_str = payload.get("root").and_then(Value::as_str).ok_or_else(|| {
        RpcError::value_error("load_frontend_architecture_contract requires 'root'")
    })?;
    let root = Path::new(root_str);
    let contract_path = root.join("contracts/frontend_conversation_architecture_v1.json");
    let raw = fs::read_to_string(&contract_path).map_err(|exc| {
        RpcError::value_error(format!("cannot read frontend architecture contract: {exc}"))
    })?;
    let document: Value = serde_json::from_str(&raw).map_err(|exc| {
        RpcError::value_error(format!("cannot read frontend architecture contract: {exc}"))
    })?;

    let Some(doc_obj) = document.as_object() else {
        return Err(RpcError::value_error(
            "unexpected frontend conversation architecture contract",
        ));
    };
    if doc_obj.get("contract").and_then(Value::as_str)
        != Some("tofu.frontend-conversation-architecture/v1")
    {
        return Err(RpcError::value_error(
            "unexpected frontend conversation architecture contract",
        ));
    }

    let Some(owners) = doc_obj.get("owners").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare owners",
        ));
    };
    if owners.is_empty() {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare owners",
        ));
    }
    for (owner, relative_val) in owners {
        let path = relative_contract_path(Some(relative_val), root, &format!("owners.{owner}"))?;
        if !path.exists() {
            let rel_str = relative_val.as_str().unwrap_or("");
            return Err(RpcError::value_error(format!(
                "owners.{owner} does not exist: {rel_str}"
            )));
        }
    }

    let Some(layers) = doc_obj.get("targetLayers").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare targetLayers",
        ));
    };
    if layers.is_empty() {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare targetLayers",
        ));
    }
    let mut layer_ids: HashSet<String> = HashSet::new();
    let mut has_null_id = false;
    for item in layers {
        if let Some(obj) = item.as_object() {
            match obj.get("id") {
                Some(Value::String(s)) => {
                    layer_ids.insert(s.clone());
                }
                None | Some(Value::Null) => {
                    has_null_id = true;
                }
                Some(other) => {
                    layer_ids.insert(other.to_string());
                }
            }
        }
    }
    if has_null_id || layer_ids.len() != layers.len() {
        return Err(RpcError::value_error(
            "targetLayers ids must be unique non-empty values",
        ));
    }
    for item in layers {
        let Some(obj) = item.as_object() else {
            return Err(RpcError::value_error(
                "targetLayers entries must be objects",
            ));
        };
        let layer_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        relative_contract_path(obj.get("root"), root, &format!("targetLayers.{layer_id}"))?;
        let Some(deps) = obj.get("mayDependOn").and_then(Value::as_array) else {
            return Err(RpcError::value_error(format!(
                "invalid dependencies for layer {layer_id}"
            )));
        };
        for dep in deps {
            let dep_str = dep.as_str().unwrap_or("");
            if !layer_ids.contains(dep_str) || dep_str == layer_id {
                return Err(RpcError::value_error(format!(
                    "invalid dependencies for layer {layer_id}"
                )));
            }
        }
    }

    let Some(debts) = doc_obj.get("legacyDebt").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare legacyDebt",
        ));
    };
    if debts.is_empty() {
        return Err(RpcError::value_error(
            "frontend architecture contract must declare legacyDebt",
        ));
    }
    let mut debt_ids: HashSet<String> = HashSet::new();
    for debt in debts {
        let Some(obj) = debt.as_object() else {
            return Err(RpcError::value_error("legacyDebt entries must be objects"));
        };
        let Some(debt_id) = obj.get("id").and_then(Value::as_str) else {
            return Err(RpcError::value_error(
                "legacyDebt ids must be unique non-empty strings",
            ));
        };
        if debt_id.is_empty() || !debt_ids.insert(debt_id.to_string()) {
            return Err(RpcError::value_error(
                "legacyDebt ids must be unique non-empty strings",
            ));
        }
        let metric = obj.get("metric").and_then(Value::as_str).unwrap_or("");
        if !matches!(metric, "file_count" | "byte_count" | "regex_count") {
            return Err(RpcError::value_error(format!(
                "legacyDebt.{debt_id} has an unsupported metric"
            )));
        }
        let Some(roots) = obj.get("roots").and_then(Value::as_array) else {
            return Err(RpcError::value_error(format!(
                "legacyDebt.{debt_id} must declare roots"
            )));
        };
        if roots.is_empty() {
            return Err(RpcError::value_error(format!(
                "legacyDebt.{debt_id} must declare roots"
            )));
        }
        for (index, root_val) in roots.iter().enumerate() {
            relative_contract_path(
                Some(root_val),
                root,
                &format!("legacyDebt.{debt_id}.roots[{index}]"),
            )?;
        }
        let Some(suffixes) = obj.get("suffixes").and_then(Value::as_array) else {
            return Err(RpcError::value_error(format!(
                "legacyDebt.{debt_id} must declare suffixes"
            )));
        };
        if suffixes.is_empty()
            || suffixes
                .iter()
                .any(|v| v.as_str().is_none_or(|s| !s.starts_with('.')))
        {
            return Err(RpcError::value_error(format!(
                "legacyDebt.{debt_id} must declare suffixes"
            )));
        }
        let max_val = obj.get("maximum").and_then(Value::as_i64);
        let target_val = obj.get("target").and_then(Value::as_i64);
        match (max_val, target_val) {
            (Some(maximum), Some(target)) if target >= 0 && maximum >= target => {}
            _ => {
                return Err(RpcError::value_error(format!(
                    "legacyDebt.{debt_id} has invalid limits"
                )));
            }
        }
        if metric == "regex_count" {
            let pattern = obj.get("pattern").and_then(Value::as_str).unwrap_or("");
            if let Err(err) = CompiledRegex::compile(pattern) {
                return Err(RpcError::value_error(format!(
                    "legacyDebt.{debt_id} has an invalid pattern: {err}"
                )));
            }
        }
    }

    Ok(document)
}

fn op_debt_source_paths(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("debt_source_paths requires 'root'"))?;
    let debt = payload
        .get("debt")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("debt_source_paths requires 'debt'"))?;
    let root = Path::new(root_str);
    let generated = generated_set(root);
    let suffixes: HashSet<String> = debt
        .get("suffixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let roots = debt
        .get("roots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for rel_val in roots {
        let Some(rel_str) = rel_val.as_str() else {
            continue;
        };
        let target = root.join(rel_str);
        if target.is_file() && has_suffix_set(&target, &suffixes) {
            if seen.insert(target.clone()) {
                paths.push(target);
            }
            continue;
        }
        if target.is_dir() {
            for entry in WalkDir::new(&target).into_iter().flatten() {
                let path = entry.into_path();
                if !path.is_file() || !has_suffix_set(&path, &suffixes) {
                    continue;
                }
                let excluded = path.components().any(|c| {
                    let s = c.as_os_str().to_string_lossy();
                    EXCLUDED_DIRECTORIES.contains(&s.as_ref())
                });
                if excluded || generated.contains(&path) {
                    continue;
                }
                if seen.insert(path.clone()) {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort_by_key(|p| path_sort_key(p));
    Ok(json!(paths
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()))
}

fn op_measure_frontend_legacy_debt(payload: &Value) -> RpcResult<Value> {
    let debt = payload
        .get("debt")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("measure_frontend_legacy_debt requires 'debt'"))?;
    let raw_paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("measure_frontend_legacy_debt requires 'paths'"))?;
    let paths: Vec<String> = raw_paths
        .iter()
        .filter_map(Value::as_str)
        .filter(|p| Path::new(p).is_file())
        .map(ToOwned::to_owned)
        .collect();
    let metric = debt.get("metric").and_then(Value::as_str).unwrap_or("");

    if metric == "file_count" {
        let rows: Vec<Value> = paths.iter().map(|p| json!([p, 1])).collect();
        return Ok(json!({"total": paths.len(), "rows": rows}));
    }
    if metric == "byte_count" {
        let mut rows: Vec<(String, u64)> = Vec::new();
        for p in paths {
            match fs::metadata(&p) {
                Ok(meta) => rows.push((p, meta.len())),
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(RpcError::os_error(e.to_string())),
            }
        }
        let total: u64 = rows.iter().map(|(_, v)| *v).sum();
        let json_rows: Vec<Value> = rows.into_iter().map(|(p, v)| json!([p, v])).collect();
        return Ok(json!({"total": total, "rows": json_rows}));
    }
    let pattern_str = debt.get("pattern").and_then(Value::as_str).unwrap_or("");
    let re = CompiledRegex::compile(pattern_str).map_err(RpcError::value_error)?;
    let mut rows: Vec<(String, usize)> = Vec::new();
    for p in paths {
        let source = match fs::read_to_string(&p) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(RpcError::os_error(e.to_string())),
        };
        let count = re.count_matches(&source);
        if count > 0 {
            rows.push((p, count));
        }
    }
    let total: usize = rows.iter().map(|(_, v)| *v).sum();
    let json_rows: Vec<Value> = rows.into_iter().map(|(p, v)| json!([p, v])).collect();
    Ok(json!({"total": total, "rows": json_rows}))
}

fn op_format_frontend_debt_violations(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("format_frontend_debt_violations requires 'root'"))?;
    let root = Path::new(root_str);
    let debts = payload
        .get("debts")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("format_frontend_debt_violations requires 'debts'"))?;
    let measurements = payload
        .get("measurements")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("format_frontend_debt_violations requires 'measurements'")
        })?;

    let mut output: Vec<String> = Vec::new();
    let mut violations: Vec<String> = Vec::new();

    for (debt_val, meas_val) in debts.iter().zip(measurements.iter()) {
        let id = debt_val.get("id").and_then(Value::as_str).unwrap_or("");
        let maximum = debt_val.get("maximum").and_then(Value::as_i64).unwrap_or(0);
        let target = debt_val.get("target").and_then(Value::as_i64).unwrap_or(0);
        let remedy = debt_val.get("remedy").and_then(Value::as_str).unwrap_or("");
        let measured = meas_val.get("total").and_then(Value::as_i64).unwrap_or(0);

        output.push(format!(
            "frontend-debt {id}: {measured} (maximum {maximum}, target {target})"
        ));
        if measured <= maximum {
            continue;
        }
        let mut rows: Vec<(String, i64)> = meas_val
            .get("rows")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let pair = item.as_array()?;
                        let p = pair.first()?.as_str()?.to_string();
                        let v = pair.get(1)?.as_i64()?;
                        Some((p, v))
                    })
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let evidence = rows
            .into_iter()
            .take(5)
            .map(|(p, v)| {
                let rel = Path::new(&p)
                    .strip_prefix(root)
                    .map(|r| r.to_string_lossy().into_owned())
                    .unwrap_or(p);
                format!("{rel}={v}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        violations.push(format!(
            "frontend legacy debt {id} grew from {maximum} to {measured}; {remedy} Largest owners: {evidence}"
        ));
    }

    Ok(json!({"output": output, "violations": violations}))
}

fn op_route_llm_bypass_violations(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("route_llm_bypass_violations requires 'root'"))?;
    let routes_root = match payload.get("routes_root").and_then(Value::as_str) {
        Some(s) => canonical_or_lex(Path::new(s)),
        None => canonical_or_lex(&Path::new(root_str).join("routes")),
    };
    let files = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("route_llm_bypass_violations requires 'files'"))?;

    let dispatch_names: HashSet<&str> = ROUTE_LLM_DISPATCH_IMPORT_NAMES.iter().copied().collect();
    let readonly_names: HashSet<&str> = ROUTE_LLM_READ_ONLY_IMPORT_NAMES.iter().copied().collect();

    let mut violations: Vec<String> = Vec::new();
    for file_val in files {
        let Some(fobj) = file_val.as_object() else {
            continue;
        };
        let path_str = fobj.get("path").and_then(Value::as_str).unwrap_or("");
        let name = fobj.get("name").and_then(Value::as_str).unwrap_or("");
        let resolved = canonical_or_lex(Path::new(path_str));
        if !under_root(&resolved, &routes_root) {
            continue;
        }
        let Some(events) = fobj.get("events").and_then(Value::as_array) else {
            continue;
        };
        for ev in events {
            let Some(arr) = ev.as_array() else {
                continue;
            };
            let kind = arr.first().and_then(Value::as_str).unwrap_or("");
            let lineno = arr.get(1).and_then(Value::as_i64).unwrap_or(0);
            if kind == "if" {
                let module = arr.get(2).and_then(Value::as_str).unwrap_or("");
                let imported: BTreeSet<String> = arr
                    .get(3)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if module == "lib.llm_dispatch" {
                    let forbidden: Vec<String> = imported
                        .iter()
                        .filter(|n| !readonly_names.contains(n.as_str()))
                        .cloned()
                        .collect();
                    if !forbidden.is_empty() {
                        violations.push(format!(
                            "{name}:{lineno}: HTTP routes must call a task/application execution owner, not LLM dispatch directly: {}",
                            py_list_repr(&forbidden)
                        ));
                    }
                } else if module.starts_with("lib.llm_dispatch.")
                    && !module.starts_with("lib.llm_dispatch.discovery")
                {
                    let allowed_discovery = module == "lib.llm_dispatch.provider_catalog_sync"
                        && imported.iter().all(|n| n == "import_listed_models");
                    if !allowed_discovery {
                        violations.push(format!(
                            "{name}:{lineno}: HTTP routes cannot import dispatcher internals: {module}"
                        ));
                    }
                } else if module == "lib.llm"
                    && imported.iter().any(|n| dispatch_names.contains(n.as_str()))
                {
                    violations.push(format!(
                        "{name}:{lineno}: HTTP routes cannot invoke provider transport directly"
                    ));
                }
            } else if kind == "at" {
                let attr = arr.get(2).and_then(Value::as_str).unwrap_or("");
                if attr == "pick_and_reserve" || attr == "pick_key_for_model" {
                    violations.push(format!(
                        "{name}:{lineno}: HTTP routes cannot reserve provider slots directly: {attr}"
                    ));
                }
            }
        }
    }
    Ok(json!(violations))
}

fn op_import_direction_violations(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("import_direction_violations requires 'root'"))?;
    let default_root_str = payload
        .get("default_root")
        .and_then(Value::as_str)
        .unwrap_or(root_str);
    let root = Path::new(root_str);
    let default_root = Path::new(default_root_str);

    let lib_root = match payload.get("lib_root").and_then(Value::as_str) {
        Some(s) => canonical_or_lex(Path::new(s)),
        None => canonical_or_lex(&root.join("lib")),
    };
    let routes_root = match payload.get("routes_root").and_then(Value::as_str) {
        Some(s) => canonical_or_lex(Path::new(s)),
        None => canonical_or_lex(&root.join("routes")),
    };
    let sidecar_root = match payload.get("sidecar_root").and_then(Value::as_str) {
        Some(s) => canonical_or_lex(Path::new(s)),
        None => canonical_or_lex(&default_root.join("lib").join("storage_authority_sql")),
    };

    let composition_roots: HashSet<PathBuf> =
        match payload.get("composition_roots").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(|s| canonical_or_lex(Path::new(s)))
                .collect(),
            None => [canonical_or_lex(
                &default_root.join("lib").join("app").join("app_assembly.py"),
            )]
            .into_iter()
            .collect(),
        };

    let shared_modules: HashSet<String> =
        match payload.get("shared_modules").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
            None => SIDECAR_SHARED_MODULES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };

    let shared_paths: HashSet<PathBuf> = match payload.get("shared_paths").and_then(Value::as_array)
    {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| canonical_or_lex(Path::new(s)))
            .collect(),
        None => SIDECAR_SHARED_MODULES
            .iter()
            .map(|m| canonical_or_lex(&default_root.join(format!("{}.py", m.replace('.', "/")))))
            .collect(),
    };

    let files = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("import_direction_violations requires 'files'"))?;

    let mut violations: Vec<String> = Vec::new();
    for file_val in files {
        let Some(fobj) = file_val.as_object() else {
            continue;
        };
        let path_str = fobj.get("path").and_then(Value::as_str).unwrap_or("");
        let name = fobj.get("name").and_then(Value::as_str).unwrap_or("");
        let resolved = canonical_or_lex(Path::new(path_str));
        let in_sidecar = under_root(&resolved, &sidecar_root);
        let in_lib = under_root(&resolved, &lib_root);
        let in_routes = under_root(&resolved, &routes_root);
        if !(in_sidecar || in_lib || in_routes) {
            continue;
        }
        let Some(events) = fobj.get("events").and_then(Value::as_array) else {
            continue;
        };
        let mut imported: Vec<(i64, String)> = Vec::new();
        for ev in events {
            let Some(arr) = ev.as_array() else {
                continue;
            };
            let kind = arr.first().and_then(Value::as_str).unwrap_or("");
            let lineno = arr.get(1).and_then(Value::as_i64).unwrap_or(0);
            if kind == "im" {
                if let Some(names) = arr.get(2).and_then(Value::as_array) {
                    for alias in names {
                        if let Some(m) = alias.as_str() {
                            imported.push((lineno, m.to_string()));
                        }
                    }
                }
            } else if kind == "if" {
                let module = arr.get(2).and_then(Value::as_str).unwrap_or("");
                imported.push((lineno, module.to_string()));
            }
        }

        for (lineno, module) in imported {
            if in_sidecar {
                let offender = SIDECAR_FORBIDDEN_IMPORTS.iter().copied().find(|prefix| {
                    matches_prefix(&module, prefix) && !shared_modules.contains(&module)
                });
                if let Some(prefix) = offender {
                    violations.push(format!(
                        "{name}:{lineno}: the storage sidecar is a separate process and cannot import {prefix} ({module}); share pure logic through a dependency-light contract module"
                    ));
                }
                continue;
            }
            if in_lib {
                if shared_paths.contains(&resolved) {
                    if (matches_prefix(&module, "lib") || matches_prefix(&module, "routes"))
                        && !shared_modules.contains(&module)
                    {
                        violations.push(format!(
                            "{name}:{lineno}: sidecar-shared contract modules may only import the standard library or other shared modules ({module})"
                        ));
                    }
                    continue;
                }
                if matches_prefix(&module, "routes") && !composition_roots.contains(&resolved) {
                    violations.push(format!(
                        "{name}:{lineno}: backend libraries never import routes ({module}); invert the dependency through a registration callback or port"
                    ));
                }
            } else if in_routes && matches_prefix(&module, "lib.storage_authority_sql") {
                violations.push(format!(
                    "{name}:{lineno}: HTTP routes reach storage through the client layer, not sidecar internals ({module})"
                ));
            }
        }
    }

    Ok(json!(violations))
}

fn op_list_lib_py_files(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("list_lib_py_files requires 'root'"))?;
    let root = Path::new(root_str);
    let lib_root = root.join("lib");
    if !lib_root.is_dir() {
        return Ok(json!([]));
    }
    let mut names: Vec<String> = Vec::new();
    let walker = WalkDir::new(&lib_root).into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy();
            return !name.starts_with('.') && !EXCLUDED_DIRECTORIES.contains(&name.as_ref());
        }
        true
    });
    for entry in walker.flatten() {
        if entry.file_type().is_dir() {
            continue;
        }
        let path = entry.into_path();
        if path.extension().and_then(|e| e.to_str()) == Some("py") {
            if let Ok(rel) = path.strip_prefix(root) {
                let posix = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                names.push(posix);
            }
        }
    }
    Ok(json!(names))
}

fn graph_reachable(graph: &BTreeMap<String, BTreeSet<String>>, start: &str) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = vec![start.to_string()];
    while let Some(node) = stack.pop() {
        if !seen.insert(node.clone()) {
            continue;
        }
        if let Some(children) = graph.get(&node) {
            for child in children {
                stack.push(child.clone());
            }
        }
    }
    seen
}

fn graph_path_to(
    graph: &BTreeMap<String, BTreeSet<String>>,
    start: &str,
    target: &str,
) -> Option<Vec<String>> {
    let mut previous: HashMap<String, Option<String>> = HashMap::new();
    previous.insert(start.to_string(), None);
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(start.to_string());
    while let Some(node) = queue.pop_front() {
        if node == target {
            let mut path: Vec<String> = Vec::new();
            let mut cur = Some(node);
            while let Some(n) = cur {
                let prev = previous.get(&n).cloned().flatten();
                path.push(n);
                cur = prev;
            }
            path.reverse();
            return Some(path);
        }
        if let Some(children) = graph.get(&node) {
            for child in children {
                if !previous.contains_key(child) {
                    previous.insert(child.clone(), Some(node.clone()));
                    queue.push_back(child.clone());
                }
            }
        }
    }
    None
}

fn storage_execution_edge(
    module: &str,
    dependency: &str,
    eager: &BTreeMap<String, BTreeSet<String>>,
    approved_edges: &HashMap<(String, String), HashSet<String>>,
) -> Vec<String> {
    let allowed = approved_edges.get(&(module.to_string(), dependency.to_string()));
    let is_allowed = |target: &str| allowed.is_some_and(|set| set.contains(target));

    if is_execution_module(dependency) {
        if is_allowed(dependency) {
            return Vec::new();
        }
        return vec![format!(
            "storage module {module} imports execution module {dependency}; move shared types/constants to a neutral contract or inject the execution port"
        )];
    }
    let reached = graph_reachable(eager, dependency);
    let mut executions: Vec<String> = reached
        .into_iter()
        .filter(|node| is_execution_module(node))
        .collect();
    executions.sort();
    let unapproved: Vec<String> = executions
        .into_iter()
        .filter(|node| !is_allowed(node))
        .collect();
    if unapproved.is_empty() {
        return Vec::new();
    }
    let target = &unapproved[0];
    let path = graph_path_to(eager, dependency, target)
        .unwrap_or_else(|| vec![dependency.to_string(), target.clone()]);
    vec![format!(
        "storage module {module} reaches execution through {}; move the shared leaf to a neutral contract or register an approved runtime exception with a reason",
        path.join(" -> ")
    )]
}

fn op_storage_execution_boundary_violations(payload: &Value) -> RpcResult<Value> {
    let files_obj = payload
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RpcError::value_error("storage_execution_boundary_violations requires 'files'")
        })?;

    let storage_roots: Vec<String> = match payload.get("storage_roots").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        None => STORAGE_IMPORT_ROOTS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let load_roots: Vec<String> = match payload.get("load_roots").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        None => STORAGE_LOAD_ROOTS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    };
    let lazy_entry = payload
        .get("lazy_entry")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let mut approved_edges: HashMap<(String, String), HashSet<String>> = HashMap::new();
    if let Some(arr) = payload.get("approved_edges").and_then(Value::as_array) {
        for item in arr {
            if let Some(row) = item.as_array() {
                if row.len() >= 4 {
                    let m = row[0].as_str().unwrap_or("").to_string();
                    let d = row[1].as_str().unwrap_or("").to_string();
                    let allowed: HashSet<String> = row[3]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    approved_edges.insert((m, d), allowed);
                }
            }
        }
    }

    let mut parsed_files: Vec<(String, Vec<ImportSpec>, Vec<ImportSpec>)> = Vec::new();
    let mut modules: HashSet<String> = HashSet::new();
    for (name, entry) in files_obj {
        let obj = entry
            .as_object()
            .ok_or_else(|| RpcError::type_error("file import entry must be an object"))?;
        let eager_specs = obj
            .get("eager")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(parse_import_spec)
                    .collect::<RpcResult<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        let all_specs = obj
            .get("all")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(parse_import_spec)
                    .collect::<RpcResult<Vec<_>>>()
            })
            .transpose()?
            .unwrap_or_default();
        modules.insert(module_name_of(name));
        parsed_files.push((name.clone(), eager_specs, all_specs));
    }

    let mut eager: BTreeMap<String, BTreeSet<String>> = modules
        .iter()
        .map(|m| (m.clone(), BTreeSet::new()))
        .collect();
    let mut all_imports: BTreeMap<String, BTreeSet<String>> = modules
        .iter()
        .map(|m| (m.clone(), BTreeSet::new()))
        .collect();

    for (name, eager_specs, all_specs) in &parsed_files {
        let module = module_name_of(name);
        let is_package = name.ends_with("__init__.py");
        for spec in eager_specs {
            for target in resolve_import(spec, &module, is_package, &modules) {
                if target != module {
                    if let Some(set) = eager.get_mut(&module) {
                        set.insert(target);
                    }
                }
            }
        }
        for spec in all_specs {
            for target in resolve_import(spec, &module, is_package, &modules) {
                if target != module {
                    if let Some(set) = all_imports.get_mut(&module) {
                        set.insert(target);
                    }
                }
            }
        }
    }

    let mut sorted_modules: Vec<String> = modules.iter().cloned().collect();
    sorted_modules.sort();
    let mut violations: BTreeSet<String> = BTreeSet::new();

    for module in &sorted_modules {
        if !storage_roots.iter().any(|p| matches_prefix(module, p)) {
            continue;
        }
        if STORAGE_IMPORT_EXCLUDED_PREFIXES
            .iter()
            .any(|p| matches_prefix(module, p))
        {
            continue;
        }
        if let Some(deps) = all_imports.get(module) {
            for dependency in deps {
                for v in storage_execution_edge(module, dependency, &eager, &approved_edges) {
                    violations.insert(v);
                }
            }
        }
    }

    for load_root in &load_roots {
        if !modules.contains(load_root) {
            continue;
        }
        let reached = graph_reachable(&eager, load_root);
        let mut executions: Vec<String> = reached
            .into_iter()
            .filter(|node| is_execution_module(node))
            .collect();
        executions.sort();
        for execution in executions {
            let allowed = approved_edges.get(&(load_root.clone(), execution.clone()));
            if allowed.is_some_and(|set| set.contains(&execution)) {
                continue;
            }
            let path = graph_path_to(&eager, load_root, &execution)
                .unwrap_or_else(|| vec![load_root.clone(), execution.clone()]);
            violations.insert(format!(
                "{load_root} eagerly reaches execution through {}; move the shared leaf to a neutral contract or register an approved exception",
                path.join(" -> ")
            ));
        }
    }

    if let Some(entry) = lazy_entry {
        if modules.contains(&entry) {
            if let Some(deps) = all_imports.get(&entry) {
                for dependency in deps {
                    for v in storage_execution_edge(&entry, dependency, &eager, &approved_edges) {
                        violations.insert(v);
                    }
                }
            }
        }
    }

    Ok(json!(violations.into_iter().collect::<Vec<_>>()))
}

fn op_module_facade_mutation_violations(payload: &Value) -> RpcResult<Value> {
    let default_root_str = payload
        .get("default_root")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            RpcError::value_error("module_facade_mutation_violations requires 'default_root'")
        })?;
    let default_root = Path::new(default_root_str);
    let allowed: HashSet<PathBuf> = match payload.get("allowed").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| canonical_or_lex(Path::new(s)))
            .collect(),
        None => [canonical_or_lex(
            &default_root.join("lib").join("llm_dispatch").join("api.py"),
        )]
        .into_iter()
        .collect(),
    };
    let files = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("module_facade_mutation_violations requires 'files'")
        })?;

    let mut violations: Vec<String> = Vec::new();
    for file_val in files {
        let Some(fobj) = file_val.as_object() else {
            continue;
        };
        let path_str = fobj.get("path").and_then(Value::as_str).unwrap_or("");
        let name = fobj.get("name").and_then(Value::as_str).unwrap_or("");
        let resolved = canonical_or_lex(Path::new(path_str));
        if allowed.contains(&resolved) {
            continue;
        }
        if let Some(events) = fobj.get("events").and_then(Value::as_array) {
            for ev in events {
                if let Some(arr) = ev.as_array() {
                    if arr.first().and_then(Value::as_str) == Some("fm") {
                        let lineno = arr.get(1).and_then(Value::as_i64).unwrap_or(0);
                        violations.push(format!(
                            "{name}:{lineno}: module-object class replacement defeats static navigation; use an explicit re-export facade"
                        ));
                    }
                }
            }
        }
    }
    Ok(json!(violations))
}

fn op_lib_init_ratchet_violations(payload: &Value) -> RpcResult<Value> {
    let init_path = payload
        .get("init_path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("lib_init_ratchet_violations requires 'init_path'"))?;
    let max_lines = payload
        .get("max_lines")
        .and_then(Value::as_u64)
        .map_or(LIB_INIT_MAX_LINES, |v| v as usize);
    let max_env_reads = payload
        .get("max_env_reads")
        .and_then(Value::as_u64)
        .map_or(LIB_INIT_MAX_ENV_READS, |v| v as usize);

    let source = match fs::read_to_string(init_path) {
        Ok(s) => s,
        Err(exc) => return Ok(json!([format!("cannot read lib/__init__.py: {exc}")])),
    };
    let lines = source.lines().count();
    let env_reads = env_read_re().find_iter(&source).count();
    if lines > max_lines || env_reads > max_env_reads {
        return Ok(json!([format!(
            "lib/__init__.py side-effect debt grew (lines {lines}/{max_lines}, env reads {env_reads}/{max_env_reads}); configuration belongs in the declared config owners, not import time"
        )]));
    }
    if lines < max_lines || env_reads < max_env_reads {
        return Ok(json!([format!(
            "lib/__init__.py side-effect debt SHRANK (lines {lines}/{max_lines}, env reads {env_reads}/{max_env_reads}) — tighten _LIB_INIT_MAX_LINES/_LIB_INIT_MAX_ENV_READS in scripts/check_architecture.py in the same change"
        )]));
    }
    Ok(json!([]))
}

fn op_lib_toplevel_ratchet_violations(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("lib_toplevel_ratchet_violations requires 'root'"))?;
    let maximum = payload
        .get("maximum")
        .and_then(Value::as_u64)
        .map_or(LIB_TOPLEVEL_MAX_FILES, |v| v as usize);
    let root = Path::new(root_str);

    let output = match Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ":(top,glob)lib/*.py",
        ])
        .current_dir(root)
        .output()
    {
        Ok(out) => out,
        Err(exc) => {
            if exc
                .to_string()
                .to_lowercase()
                .contains("not a git repository")
            {
                return Ok(json!([]));
            }
            return Ok(json!([format!(
                "cannot enumerate lib/ top-level modules: {exc}"
            )]));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_lowercase().contains("not a git repository") {
            return Ok(json!([]));
        }
        return Ok(json!([format!(
            "cannot enumerate lib/ top-level modules: git exited {}: {}",
            output.status,
            stderr.trim()
        )]));
    }

    let mut seen: HashSet<String> = HashSet::new();
    for raw in output.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw).into_owned();
        seen.insert(rel);
    }
    let count = seen
        .iter()
        .filter(|rel| rel.matches('/').count() == 1 && root.join(rel).is_file())
        .count();

    if count > maximum {
        return Ok(json!([format!(
            "lib/ top-level modules grew {maximum} -> {count}; new modules belong in (or as) a routed domain package — see lib/AGENTS.md"
        )]));
    }
    if count < maximum {
        return Ok(json!([format!(
            "lib/ top-level modules SHRANK {maximum} -> {count} — tighten _LIB_TOPLEVEL_MAX_FILES in scripts/check_architecture.py in the same change"
        )]));
    }
    Ok(json!([]))
}

fn op_project_registry_owner_violations(payload: &Value) -> RpcResult<Value> {
    let root_str = payload.get("root").and_then(Value::as_str).ok_or_else(|| {
        RpcError::value_error("project_registry_owner_violations requires 'root'")
    })?;
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("project_registry_owner_violations requires 'paths'")
        })?;
    let resolved_root = canonical_or_lex(Path::new(root_str));
    let re = project_registry_re();

    let mut violations: Vec<String> = Vec::new();
    for pval in paths {
        let Some(pstr) = pval.as_str() else {
            continue;
        };
        let path = Path::new(pstr);
        if path.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let resolved = canonical_or_lex(path);
        let rel_path = resolved.strip_prefix(&resolved_root).map_err(|_| {
            RpcError::value_error(format!(
                "{} is not in the subpath of {}",
                resolved.display(),
                resolved_root.display()
            ))
        })?;
        let relative = rel_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let Ok(source) = fs::read_to_string(path) else {
            continue;
        };
        for (idx, line) in source.lines().enumerate() {
            let line_number = idx + 1;
            for m in re.find_iter(line) {
                let sym = m.as_str();
                let allowed = match sym {
                    "get_recent_projects" => {
                        PROJECT_REGISTRY_RECENT_OWNERS.contains(&relative.as_str())
                    }
                    "owner_folders" => PROJECT_REGISTRY_FOLDER_OWNERS.contains(&relative.as_str()),
                    _ => true,
                };
                if !allowed {
                    violations.push(format!(
                        "{relative}:{line_number}: {sym} is read only by its owners; ask lib.router.registered_projects whether a path is a registered project (recent projects are navigation history)"
                    ));
                }
            }
        }
    }
    Ok(json!(violations))
}

fn op_import_cycle_violations(payload: &Value) -> RpcResult<Value> {
    let cycles_arr = payload
        .get("cycles")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("import_cycle_violations requires 'cycles'"))?;
    let cycles: Vec<BTreeSet<String>> = cycles_arr
        .iter()
        .map(|c| {
            c.as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();

    let frozen: Vec<BTreeSet<String>> = match payload.get("frozen").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .map(|c| {
                c.as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect(),
        None => FROZEN_IMPORT_CYCLES
            .iter()
            .map(|group| group.iter().map(|s| (*s).to_string()).collect())
            .collect(),
    };

    let mut violations: Vec<String> = Vec::new();
    for members in &cycles {
        if frozen.contains(members) {
            continue;
        }
        let known = frozen.iter().find(|base| members.is_subset(base));
        let sorted_members: Vec<String> = members.iter().cloned().collect();
        if known.is_none() {
            violations.push(format!(
                "new module-level import cycle: {}; move the shared piece to a leaf module or import lazily at the use site",
                sorted_members.join(" -> ")
            ));
        } else {
            violations.push(format!(
                "import cycle shrank to {}; tighten _FROZEN_IMPORT_CYCLES in scripts/check_architecture.py in the same change",
                py_list_repr(&sorted_members)
            ));
        }
    }

    for base in &frozen {
        if !cycles.iter().any(|members| !members.is_disjoint(base)) {
            if let Some(first) = base.iter().next() {
                violations.push(format!(
                    "frozen import cycle {first}... is gone; remove it from _FROZEN_IMPORT_CYCLES in scripts/check_architecture.py"
                ));
            }
        }
    }

    Ok(json!(violations))
}

fn op_check_retired_paths(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("check_retired_paths requires 'root'"))?;
    let retired = payload
        .get("retired_paths")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("check_retired_paths requires 'retired_paths'"))?;
    let root = Path::new(root_str);
    let mut violations: Vec<String> = Vec::new();
    for pval in retired {
        let Some(pstr) = pval.as_str() else {
            continue;
        };
        let path = Path::new(pstr);
        if path.exists() {
            let rel = path
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_else(|_| pstr.to_string());
            violations.push(format!("{rel}: retired path exists"));
        }
    }
    Ok(json!(violations))
}

fn op_scan_forbidden_text(payload: &Value) -> RpcResult<Value> {
    let root_str = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("scan_forbidden_text requires 'root'"))?;
    let root = Path::new(root_str);
    let existing = payload
        .get("existing_violations")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let patterns_arr = payload
        .get("forbidden_text")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("scan_forbidden_text requires 'forbidden_text'"))?;

    let mut rules: Vec<(CompiledRegex, String)> = Vec::with_capacity(patterns_arr.len());
    for pair in patterns_arr {
        if let Some(arr) = pair.as_array() {
            if arr.len() >= 2 {
                let pat = arr[0].as_str().unwrap_or("");
                let reason = arr[1].as_str().unwrap_or("").to_string();
                let compiled = CompiledRegex::compile(pat).map_err(RpcError::value_error)?;
                rules.push((compiled, reason));
            }
        }
    }

    let mut violations: Vec<String> = Vec::new();
    let mut checked_sources: usize = 0;

    if let Some(provided) = payload.get("provided_entries").and_then(Value::as_array) {
        for entry in provided {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            if let Some(err) = obj.get("error").and_then(Value::as_str) {
                violations.push(err.to_string());
                continue;
            }
            let rel = obj.get("rel").and_then(Value::as_str).unwrap_or("");
            let Some(source) = obj.get("text").and_then(Value::as_str) else {
                continue;
            };
            checked_sources += 1;
            scan_source_lines(rel, source, &rules, existing, &mut violations);
            if existing + violations.len() >= 100 {
                break;
            }
        }
    } else if let Some(source_paths) = payload.get("source_paths").and_then(Value::as_array) {
        for pval in source_paths {
            let Some(pstr) = pval.as_str() else {
                continue;
            };
            let path = Path::new(pstr);
            let rel = path
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_else(|_| pstr.to_string());
            let source = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    violations.push(format!("{rel}: cannot read authored source: {e}"));
                    continue;
                }
            };
            checked_sources += 1;
            scan_source_lines(&rel, &source, &rules, existing, &mut violations);
            if existing + violations.len() >= 100 {
                break;
            }
        }
    }

    Ok(json!({
        "violations": violations,
        "checked_sources": checked_sources,
    }))
}

fn scan_source_lines(
    rel: &str,
    source: &str,
    rules: &[(CompiledRegex, String)],
    existing: usize,
    violations: &mut Vec<String>,
) {
    for (idx, line) in source.lines().enumerate() {
        let line_number = idx + 1;
        for (pattern, reason) in rules {
            if let Some(matched) = pattern.find_first(line) {
                violations.push(format!(
                    "{rel}:{line_number}: {reason}: {}",
                    py_repr(matched)
                ));
                break;
            }
        }
        if existing + violations.len() >= 100 {
            break;
        }
    }
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "authored_sources" => op_authored_sources(payload),
        "load_frontend_architecture_contract" => op_load_frontend_architecture_contract(payload),
        "debt_source_paths" => op_debt_source_paths(payload),
        "measure_frontend_legacy_debt" => op_measure_frontend_legacy_debt(payload),
        "format_frontend_debt_violations" => op_format_frontend_debt_violations(payload),
        "route_llm_bypass_violations" => op_route_llm_bypass_violations(payload),
        "import_direction_violations" => op_import_direction_violations(payload),
        "list_lib_py_files" => op_list_lib_py_files(payload),
        "storage_execution_boundary_violations" => {
            op_storage_execution_boundary_violations(payload)
        }
        "module_facade_mutation_violations" => op_module_facade_mutation_violations(payload),
        "lib_init_ratchet_violations" => op_lib_init_ratchet_violations(payload),
        "lib_toplevel_ratchet_violations" => op_lib_toplevel_ratchet_violations(payload),
        "project_registry_owner_violations" => op_project_registry_owner_violations(payload),
        "import_cycle_violations" => op_import_cycle_violations(payload),
        "check_retired_paths" => op_check_retired_paths(payload),
        "scan_forbidden_text" => op_scan_forbidden_text(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.check_architecture op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_repr_matches_python_quotes_and_escapes() {
        assert_eq!(py_repr("RETIRED_TOKEN"), "'RETIRED_TOKEN'");
        assert_eq!(py_repr("a'b"), "\"a'b\"");
        assert_eq!(py_repr("a'\"b"), "'a\\'\"b'");
    }

    #[test]
    fn import_cycle_violations_detects_exact_new_shrunk_and_gone() {
        let frozen = json!([["lib.a", "lib.b", "lib.c"]]);
        let ok = dispatch(
            "import_cycle_violations",
            &json!({"cycles": [["lib.a", "lib.b", "lib.c"]], "frozen": frozen}),
        )
        .expect("ok");
        assert_eq!(ok, json!([]));

        let added = dispatch(
            "import_cycle_violations",
            &json!({"cycles": [["lib.a", "lib.b", "lib.c"], ["lib.x", "lib.y"]], "frozen": frozen}),
        )
        .expect("added");
        assert!(added[0]
            .as_str()
            .unwrap()
            .starts_with("new module-level import cycle: lib.x -> lib.y"));

        let shrank = dispatch(
            "import_cycle_violations",
            &json!({"cycles": [["lib.a", "lib.b"]], "frozen": frozen}),
        )
        .expect("shrank");
        assert!(shrank[0]
            .as_str()
            .unwrap()
            .contains("tighten _FROZEN_IMPORT_CYCLES"));

        let gone = dispatch(
            "import_cycle_violations",
            &json!({"cycles": [], "frozen": frozen}),
        )
        .expect("gone");
        assert!(gone[0].as_str().unwrap().contains("is gone"));
    }

    #[test]
    fn route_llm_bypass_enforces_rules() {
        let res = dispatch(
            "route_llm_bypass_violations",
            &json!({
                "root": "/repo",
                "routes_root": "/repo/routes",
                "files": [{
                    "path": "/repo/routes/bad.py",
                    "name": "bad.py",
                    "events": [
                        ["if", 1, "lib.llm_dispatch", ["async_dispatch_stream"]],
                        ["if", 2, "lib.llm_dispatch.provider_catalog_sync", ["import_listed_models"]],
                        ["if", 3, "lib.llm_dispatch.provider_catalog_sync", ["sweep_once"]],
                        ["at", 4, "pick_and_reserve"]
                    ]
                }]
            }),
        )
        .expect("route bypass");
        let arr = res.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert!(arr[0].as_str().unwrap().contains("LLM dispatch directly"));
        assert!(arr[1].as_str().unwrap().starts_with("bad.py:3:"));
        assert!(arr[2]
            .as_str()
            .unwrap()
            .contains("reserve provider slots directly"));
    }

    #[test]
    fn storage_execution_boundary_detects_direct_and_transitive_and_honors_approval() {
        let files = json!({
            "lib/__init__.py": {"eager": [], "all": []},
            "lib/agent_core/__init__.py": {"eager": [], "all": []},
            "lib/agent_core/failures.py": {"eager": [], "all": []},
            "lib/contracts/__init__.py": {"eager": [], "all": []},
            "lib/contracts/errors.py": {
                "eager": [{"is_import": false, "module": "lib.agent_core.failures", "level": 0, "names": ["StorageError"]}],
                "all": [{"is_import": false, "module": "lib.agent_core.failures", "level": 0, "names": ["StorageError"]}]
            },
            "lib/storage/__init__.py": {"eager": [], "all": []},
            "lib/storage/errors.py": {
                "eager": [{"is_import": false, "module": "lib.contracts.errors", "level": 0, "names": ["StorageError"]}],
                "all": [{"is_import": false, "module": "lib.contracts.errors", "level": 0, "names": ["StorageError"]}]
            }
        });
        let v = dispatch(
            "storage_execution_boundary_violations",
            &json!({"files": files, "load_roots": [], "lazy_entry": null, "approved_edges": []}),
        )
        .expect("boundary");
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]
            .as_str()
            .unwrap()
            .contains("lib.contracts.errors -> lib.agent_core.failures"));

        let v_ok = dispatch(
            "storage_execution_boundary_violations",
            &json!({
                "files": files,
                "load_roots": [],
                "lazy_entry": null,
                "approved_edges": [["lib.storage.errors", "lib.contracts.errors", "ok", ["lib.agent_core.failures"]]]
            }),
        )
        .expect("approved");
        assert_eq!(v_ok, json!([]));
    }

    #[test]
    fn scan_forbidden_text_respects_100_cap_and_provided_errors() {
        let res = dispatch(
            "scan_forbidden_text",
            &json!({
                "root": "/repo",
                "existing_violations": 0,
                "forbidden_text": [["RETIRED_TOKEN", "test violation"]],
                "provided_entries": [
                    {"rel": "a.py", "text": "RETIRED_TOKEN = True\n", "error": null},
                    {"rel": "b.py", "text": null, "error": "b.py: cannot read authored source: denied"}
                ]
            }),
        )
        .expect("scan");
        assert_eq!(res["checked_sources"], 1);
        let vs = res["violations"].as_array().unwrap();
        assert_eq!(vs.len(), 2);
        assert_eq!(vs[0], "a.py:1: test violation: 'RETIRED_TOKEN'");
        assert_eq!(vs[1], "b.py: cannot read authored source: denied");
    }
}
