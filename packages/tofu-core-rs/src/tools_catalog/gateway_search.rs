//! Local BM25 + semantic-concept Tool Search catalog engine and gateway call
//! normalization (`search_executable_catalog`, `resolve_catalog_name`,
//! `normalize_schema_value`, `normalize_unified_execute_payload`,
//! `normalize_gateway_call`, `normalize_execute_request`).
//!
//! Mirrors the search & call-normalization half of `packages/tofu-core-rs/src/tools_catalog`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::tools_catalog::background_guidance::{
    project_background_search_document, project_background_tool_guidance,
};
use crate::tools_catalog::contracts::{
    clamp_tool_arguments_from_documents, clone_decoded_result_schema, display_text_warning,
    json_type_name, matches_type, validate_tool_arguments_from_documents,
};
use crate::tools_catalog::discovery::{extract_terms, is_name_weighted_concept};
use crate::tools_catalog::error::{ToolsError, ToolsResult};
use crate::tools_catalog::gateway_schema::{
    catalog_index, is_gateway_tool_name, EXECUTE_NAME, EXECUTE_PROGRAM_NAME,
    LOCAL_TOOL_SEARCH_DEFAULT_LIMIT, LOCAL_TOOL_SEARCH_MAX_CURSOR_CHARS,
    LOCAL_TOOL_SEARCH_MAX_LIMIT, LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS,
    LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS, LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS,
};
use crate::tools_catalog::json_exact::{dump_python_json, parse_exact_json};

const SEARCH_NOTICE: &str =
    "Call execute_tools with a result's exact name and arguments matching arguments_schema.";
const DISCLOSED_OMITTED_HINT: &str =
    " Tools already disclosed by earlier searches in this task are omitted from results — call them through execute_tools by exact name, or search the exact name to see the schema again.";

const SEARCH_SCHEMA_KEYS: &[&str] = &[
    "type",
    "enum",
    "const",
    "default",
    "required",
    "additionalProperties",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "uniqueItems",
    "format",
    "pattern",
    "nullable",
];

fn name_shaped_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_]+$").expect("valid regex"))
}

fn mcp_short_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_-]+$").expect("valid regex"))
}

fn int_str_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[+-]?\d+$").expect("valid regex"))
}

fn float_str_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[+-]?(?:\d+(?:\.\d*)?|\.\d+)$").expect("valid regex"))
}

fn json_obj_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^\{\s*""#).expect("valid regex"))
}

pub fn mcp_tail_name(name: &str) -> &str {
    let Some(rest) = name.strip_prefix("mcp__") else {
        return "";
    };
    match rest.split_once("__") {
        Some((_, tail)) => tail,
        None => "",
    }
}

pub fn cursor_encode(offset: usize) -> String {
    URL_SAFE_NO_PAD.encode(offset.to_string().as_bytes())
}

pub fn cursor_decode(cursor: &str) -> Result<usize, &'static str> {
    if cursor.is_empty() {
        return Ok(0);
    }
    if cursor.chars().count() > LOCAL_TOOL_SEARCH_MAX_CURSOR_CHARS {
        return Err("invalid_cursor");
    }
    let trimmed = cursor.trim_end_matches('=');
    let raw = URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .map_err(|_| "invalid_cursor")?;
    let s = std::str::from_utf8(&raw).map_err(|_| "invalid_cursor")?;
    let n: i64 = s.parse().map_err(|_| "invalid_cursor")?;
    Ok(n.max(0) as usize)
}

pub fn search_execution_notice(execution_gateway: &str) -> &'static str {
    if execution_gateway == EXECUTE_NAME {
        return "Call execute with the exact retrieved name and arguments matching arguments_schema, using a JSON calls batch.";
    }
    if execution_gateway == EXECUTE_PROGRAM_NAME {
        return "Use execute_program with code calling await tools.invoke(name, arguments), using the exact retrieved name and arguments matching arguments_schema.";
    }
    SEARCH_NOTICE
}

fn disclosed_omitted_hint(execution_gateway: &str) -> String {
    if execution_gateway == EXECUTE_NAME || execution_gateway == EXECUTE_PROGRAM_NAME {
        format!(
            " Previously disclosed unchanged schemas are omitted; {} Search the exact name to see its schema again.",
            search_execution_notice(execution_gateway)
        )
    } else {
        DISCLOSED_OMITTED_HINT.to_string()
    }
}

fn ambiguous_suffix_notice(
    query_text: &str,
    matches: &[String],
    execution_gateway: &str,
) -> String {
    let shown: String = matches
        .iter()
        .take(8)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if execution_gateway == EXECUTE_NAME || execution_gateway == EXECUTE_PROGRAM_NAME {
        format!(
            "Short name '{query_text}' matches several tools: {shown}. {} Choose one full name, or search it to see its schema.",
            search_execution_notice(execution_gateway)
        )
    } else {
        format!(
            "Short name '{query_text}' matches {} tools in this task's catalog: {shown}. Call execute_tools with one full name, or search one full name to see its schema. Do not search the short name again.",
            matches.len()
        )
    }
}

fn search_notice(
    missing_name: &str,
    hint_ns: &str,
    already_visible: &str,
    already_disclosed: &str,
    execution_gateway: &str,
) -> String {
    if !already_visible.is_empty() {
        return format!(
            "Tool '{already_visible}' is already available directly in this model request. Call it directly instead of searching for or routing it through {execution_gateway}."
        );
    }
    if !already_disclosed.is_empty() {
        if execution_gateway == EXECUTE_NAME || execution_gateway == EXECUTE_PROGRAM_NAME {
            return format!(
                "Tool '{already_disclosed}' was previously disclosed and is not directly visible. {} Do not search for this name again.",
                search_execution_notice(execution_gateway)
            );
        }
        return format!(
            "Tool '{already_disclosed}' was already disclosed by an earlier search in this task (schema unchanged); it is returned below for convenience. It is NOT in your direct tool list — call it through execute_tools with the exact name and the arguments_schema shown. Do not search for this name again."
        );
    }
    if !missing_name.is_empty() {
        return format!(
            "No tool named '{missing_name}' is executable in this model round (exact-name lookup). No partial-name substitutes are returned. Do not search for this name again while availability is unchanged; inspect capability_availability when provided, or proceed with another capability. The catalog is refreshed on later rounds."
        );
    }
    if !hint_ns.is_empty() {
        return format!(
            "A tool with this exact name exists under namespace '{hint_ns}' — re-run with that namespace (or omit the namespace filter). {}",
            search_execution_notice(execution_gateway)
        );
    }
    search_execution_notice(execution_gateway).to_string()
}

fn bounded_summary(value: &str, limit: usize) -> String {
    let compact: String = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= limit {
        return compact;
    }
    let cut = limit.saturating_sub(1).max(1);
    let prefix: String = compact.chars().take(cut).collect();
    format!("{}\u{2026}", prefix.trim_end())
}

fn compact_arguments_schema(schema: &Value, include_descriptions: bool, depth: usize) -> Value {
    let Some(map) = schema.as_object() else {
        return if depth == 0 {
            json!({"type": "object", "properties": {}})
        } else {
            json!({})
        };
    };
    if depth > 8 {
        return if depth == 0 {
            json!({"type": "object", "properties": {}})
        } else {
            json!({})
        };
    }
    let mut out = Map::new();
    for (k, v) in map {
        if SEARCH_SCHEMA_KEYS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    if include_descriptions {
        if let Some(desc) = map
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.insert(
                "description".into(),
                Value::String(bounded_summary(desc, 180)),
            );
        }
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut out_props = Map::new();
        for (name, val) in props {
            if val.is_object() {
                out_props.insert(
                    name.clone(),
                    compact_arguments_schema(val, include_descriptions, depth + 1),
                );
            }
        }
        out.insert("properties".into(), Value::Object(out_props));
    }
    if let Some(items) = map.get("items").filter(|v| v.is_object()) {
        out.insert(
            "items".into(),
            compact_arguments_schema(items, include_descriptions, depth + 1),
        );
    }
    for choice_key in ["oneOf", "anyOf", "allOf"] {
        if let Some(choices) = map.get(choice_key).and_then(Value::as_array) {
            let compacted: Vec<Value> = choices
                .iter()
                .take(16)
                .filter(|c| c.is_object())
                .map(|c| compact_arguments_schema(c, include_descriptions, depth + 1))
                .collect();
            out.insert(choice_key.into(), Value::Array(compacted));
        }
    }
    if depth == 0 {
        out.entry("type".to_string())
            .or_insert_with(|| Value::String("object".into()));
        out.entry("properties".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    Value::Object(out)
}

fn wants_ptc_program_manual(qlower: &str) -> bool {
    matches!(
        qlower,
        "execute" | "javascript" | "js" | "program" | "ptc" | "execute_program"
    ) || qlower.contains("javascript")
        || qlower.contains("programmatic")
        || qlower.contains("ptc")
}

fn compact_contract_errors(value: Option<&Value>) -> Vec<Value> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for err in arr {
        let Some(em) = err.as_object() else {
            continue;
        };
        let mut row = Map::new();
        for key in ["code", "message", "retry_hint"] {
            if let Some(s) = em
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                row.insert(key.into(), Value::String(bounded_summary(s, 180)));
            }
        }
        if !row.is_empty() {
            rows.push(Value::Object(row));
        }
        if rows.len() >= 8 {
            break;
        }
    }
    rows
}

fn private_search_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(map)) => map
            .values()
            .map(|v| private_search_text(Some(v)))
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| private_search_text(Some(v)))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

pub struct SearchRequest<'a> {
    pub catalog: &'a [Value],
    pub query: &'a str,
    pub namespace: &'a str,
    pub limit: Option<i64>,
    pub cursor: &'a str,
    pub namespace_by_name: &'a Map<String, Value>,
    pub search_text_by_name: &'a Map<String, Value>,
    pub contract_documents_by_name: &'a Map<String, Value>,
    pub visible_names: &'a HashSet<String>,
    pub disclosed_names: &'a HashSet<String>,
    pub execution_gateway: &'a str,
    pub pre_resolved_alias: Option<(&'a str, &'a str)>, // (resolved_name, legacy_name)
}

pub fn search_executable_catalog(req: &SearchRequest<'_>) -> Value {
    let query_text = req.query.trim();
    if query_text.is_empty() {
        return json!({
            "status": "error",
            "error": {"code": "invalid_query", "message": "query must be non-empty"},
        });
    }
    if query_text.chars().count() > LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS {
        return json!({
            "status": "error",
            "error": {
                "code": "invalid_query",
                "message": "query exceeds the Tool Search character limit",
                "max_chars": LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS,
            },
        });
    }
    let wanted = req
        .limit
        .unwrap_or(LOCAL_TOOL_SEARCH_DEFAULT_LIMIT as i64)
        .clamp(1, LOCAL_TOOL_SEARCH_MAX_LIMIT as i64) as usize;
    let offset = match cursor_decode(req.cursor) {
        Ok(o) => o,
        Err(_) => {
            return json!({
                "status": "error",
                "error": {"code": "invalid_cursor", "message": "cursor is not valid"},
            });
        }
    };

    let mut ns_filter = req.namespace.trim().to_lowercase();
    if ns_filter.chars().count() > LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS {
        return json!({
            "status": "error",
            "error": {
                "code": "invalid_namespace",
                "message": "namespace exceeds the Tool Search character limit",
                "max_chars": LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS,
            },
        });
    }

    let mut qlower = query_text.to_lowercase();
    if let Some(stripped) = qlower.strip_prefix('+') {
        if name_shaped_re().is_match(stripped) {
            qlower = stripped.to_string();
        }
    }

    let indexed_catalog = catalog_index(req.catalog);
    let ns_of = |name: &str| -> String {
        req.namespace_by_name
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("general")
            .to_lowercase()
    };

    if !ns_filter.is_empty() && ns_filter != "mcp" {
        let available_namespaces: HashSet<String> = indexed_catalog
            .keys()
            .filter(|n| !is_gateway_tool_name(n))
            .map(|n| ns_of(n))
            .collect();
        if !available_namespaces.contains(&ns_filter) {
            let candidate = ns_filter
                .strip_prefix("mcp__")
                .or_else(|| ns_filter.strip_prefix("mcp_"))
                .unwrap_or("");
            if !candidate.is_empty() {
                let prefix_check = format!("mcp__{candidate}__");
                if indexed_catalog.keys().any(|name| {
                    name.to_lowercase().starts_with(&prefix_check) && ns_of(name) == candidate
                }) {
                    ns_filter = candidate.to_string();
                }
            }
        }
    }

    let visible_cf: HashSet<String> = req
        .visible_names
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let visible_name_set: HashSet<String> = indexed_catalog
        .keys()
        .filter(|n| visible_cf.contains(&n.to_lowercase()))
        .cloned()
        .collect();
    let disclosed_cf: HashSet<String> = req
        .disclosed_names
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let disclosed_name_set: HashSet<String> = indexed_catalog
        .keys()
        .filter(|n| disclosed_cf.contains(&n.to_lowercase()) && !visible_name_set.contains(*n))
        .cloned()
        .collect();
    let hidden_name_set: HashSet<String> = visible_name_set
        .union(&disclosed_name_set)
        .cloned()
        .collect();

    let name_case: HashMap<String, String> = indexed_catalog
        .keys()
        .filter(|n| !is_gateway_tool_name(n))
        .map(|n| (n.to_lowercase(), n.clone()))
        .collect();

    let mut exact_lookup_name: Option<String> = name_case.get(&qlower).cloned();
    let mut legacy_lookup_name = String::new();
    if exact_lookup_name.is_none() && qlower.contains('_') && name_shaped_re().is_match(&qlower) {
        if let Some((resolved, legacy)) = req.pre_resolved_alias {
            if name_case.values().any(|v| v == resolved) {
                exact_lookup_name = Some(resolved.to_string());
                legacy_lookup_name = legacy.to_string();
            }
        }
    }

    let mut suffix_lookup_name = String::new();
    let mut ambiguous_suffix_names: Vec<String> = Vec::new();
    if exact_lookup_name.is_none()
        && (qlower.contains('_') || qlower.contains('-'))
        && mcp_short_name_re().is_match(&qlower)
    {
        let mut tail_matches: Vec<String> = name_case
            .values()
            .filter(|name| mcp_tail_name(name).to_lowercase() == qlower)
            .cloned()
            .collect();
        tail_matches.sort();
        tail_matches.dedup();
        if tail_matches.len() == 1 {
            exact_lookup_name = Some(tail_matches.remove(0));
            suffix_lookup_name = query_text.to_string();
        } else if tail_matches.len() > 1 {
            ambiguous_suffix_names = tail_matches;
        }
    }

    let already_visible_name = exact_lookup_name
        .as_ref()
        .filter(|n| visible_name_set.contains(*n))
        .cloned()
        .unwrap_or_default();
    let already_disclosed_name = exact_lookup_name
        .as_ref()
        .filter(|n| disclosed_name_set.contains(*n))
        .cloned()
        .unwrap_or_default();

    struct DocEntry<'a> {
        name: String,
        tool: &'a Value,
        ns: String,
        terms: Vec<String>,
    }

    let mut docs: Vec<DocEntry<'_>> = Vec::new();
    for (name, tool) in &indexed_catalog {
        if is_gateway_tool_name(name) || hidden_name_set.contains(name) {
            continue;
        }
        let fn_obj = tool
            .get("function")
            .and_then(Value::as_object)
            .or_else(|| tool.as_object());
        let ns = ns_of(name);
        if !ns_filter.is_empty()
            && ns != ns_filter
            && !(ns_filter == "mcp" && name.starts_with("mcp__"))
        {
            continue;
        }
        let prop_names: String = fn_obj
            .and_then(|f| f.get("parameters"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("properties"))
            .and_then(Value::as_object)
            .map(|props| {
                props
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let desc = fn_obj
            .and_then(|f| f.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name_terms = extract_terms(&name.to_lowercase());
        let desc_terms = extract_terms(&desc.to_lowercase());
        let priv_terms =
            extract_terms(&private_search_text(req.search_text_by_name.get(name)).to_lowercase());
        let prop_terms = extract_terms(&prop_names.to_lowercase());
        let mut terms = Vec::with_capacity(
            name_terms.len() * 3 + desc_terms.len() * 2 + priv_terms.len() * 3 + prop_terms.len(),
        );
        for _ in 0..3 {
            terms.extend(name_terms.iter().cloned());
        }
        for _ in 0..2 {
            terms.extend(desc_terms.iter().cloned());
        }
        for _ in 0..3 {
            terms.extend(priv_terms.iter().cloned());
        }
        terms.extend(prop_terms);
        docs.push(DocEntry {
            name: name.clone(),
            tool,
            ns,
            terms,
        });
    }

    let raw_qterms = extract_terms(&query_text.to_lowercase());
    let mut qterms: Vec<String> = Vec::new();
    let mut qterms_seen: HashSet<String> = HashSet::new();
    for t in raw_qterms {
        if qterms_seen.insert(t.clone()) {
            qterms.push(t);
        }
    }
    let qconcepts: HashSet<&str> = qterms
        .iter()
        .map(String::as_str)
        .filter(|t| t.starts_with('@'))
        .collect();

    let mut missing_name = String::new();
    let mut hint_ns = String::new();
    if qlower.contains('_') && name_shaped_re().is_match(&qlower) {
        if exact_lookup_name.is_none() && ambiguous_suffix_names.is_empty() {
            missing_name = qlower.clone();
        } else if let Some(ref exact) = exact_lookup_name {
            if !ns_filter.is_empty()
                && already_disclosed_name.is_empty()
                && !docs.iter().any(|d| &d.name == exact)
            {
                hint_ns = ns_of(exact);
            }
        }
    }

    if !missing_name.is_empty() || (docs.is_empty() && already_disclosed_name.is_empty()) {
        let mut notice = search_notice(
            &missing_name,
            &hint_ns,
            &already_visible_name,
            "",
            req.execution_gateway,
        );
        let mut out = Map::new();
        out.insert("status".into(), Value::String("ok".into()));
        out.insert("query".into(), Value::String(query_text.to_string()));
        out.insert("items".into(), Value::Array(Vec::new()));
        out.insert(
            "execute_with".into(),
            Value::String(req.execution_gateway.to_string()),
        );
        out.insert("next_cursor".into(), Value::Null);
        out.insert("total".into(), Value::Number(0.into()));
        if wants_ptc_program_manual(&qlower) {
            out.insert(
                "program_manual".into(),
                Value::String(crate::tools_catalog::gateway_schema::PTC_PROGRAM_MANUAL.to_owned()),
            );
        }
        if !missing_name.is_empty() {
            out.insert("missing_name".into(), Value::String(missing_name.clone()));
        }
        if !already_visible_name.is_empty() {
            out.insert(
                "already_visible".into(),
                Value::String(already_visible_name.clone()),
            );
        }
        if !ambiguous_suffix_names.is_empty() {
            let amb: Vec<Value> = ambiguous_suffix_names
                .iter()
                .take(8)
                .cloned()
                .map(Value::String)
                .collect();
            out.insert("ambiguous_names".into(), Value::Array(amb));
            notice =
                ambiguous_suffix_notice(query_text, &ambiguous_suffix_names, req.execution_gateway);
        } else if !disclosed_name_set.is_empty() {
            notice.push_str(&disclosed_omitted_hint(req.execution_gateway));
        }

        let namespace_exists = indexed_catalog
            .keys()
            .filter(|n| !is_gateway_tool_name(n))
            .any(|name| {
                ns_of(name) == ns_filter || (ns_filter == "mcp" && name.starts_with("mcp__"))
            });
        if !ns_filter.is_empty()
            && !namespace_exists
            && missing_name.is_empty()
            && ambiguous_suffix_names.is_empty()
            && already_visible_name.is_empty()
        {
            let mut available: Vec<String> = indexed_catalog
                .keys()
                .filter(|n| !is_gateway_tool_name(n))
                .map(|n| ns_of(n))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            available.sort();
            out.insert(
                "available_namespaces".into(),
                Value::Array(available.iter().cloned().map(Value::String).collect()),
            );
            notice.push_str(&format!(
                " No tool in this task's catalog lives under namespace '{ns_filter}' — available namespaces: {}. Re-run the search without the namespace filter, or use one of these.",
                available.join(", ")
            ));
        }
        out.insert("notice".into(), Value::String(notice));
        return Value::Object(out);
    }

    // BM25 + semantic concept scoring
    let mut doc_freq: HashMap<&str, usize> = HashMap::new();
    for doc in &docs {
        let uniq: HashSet<&str> = doc.terms.iter().map(String::as_str).collect();
        for term in uniq {
            *doc_freq.entry(term).or_insert(0) += 1;
        }
    }
    let total_docs = docs.len();
    let avg_len =
        docs.iter().map(|d| d.terms.len()).sum::<usize>() as f64 / (total_docs.max(1) as f64);

    struct ScoredRow<'a> {
        neg_score: f64,
        position: isize,
        name: String,
        tool: &'a Value,
        ns: String,
    }

    let mut scored: Vec<ScoredRow<'_>> = Vec::new();
    for (position, doc) in docs.iter().enumerate() {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for term in &doc.terms {
            *counts.entry(term.as_str()).or_insert(0) += 1;
        }
        let mut score = 0.0f64;
        for term in &qterms {
            let freq = *counts.get(term.as_str()).unwrap_or(&0);
            if freq == 0 {
                continue;
            }
            let df = *doc_freq.get(term.as_str()).unwrap_or(&0) as f64;
            let idf = (1.0 + (total_docs as f64 - df + 0.5) / (df + 0.5)).ln();
            let denom =
                freq as f64 + 1.2 * (0.25 + 0.75 * (doc.terms.len() as f64) / avg_len.max(1.0));
            score += idf * (freq as f64 * 2.2) / denom;
        }
        let doc_term_set: HashSet<&str> = counts.keys().copied().collect();
        let concept_hits = qconcepts.intersection(&doc_term_set).count();
        score += 1.5 * (concept_hits as f64);

        let lname = doc.name.to_lowercase();
        let name_terms = extract_terms(&lname);
        let name_concepts: HashSet<&str> = name_terms
            .iter()
            .map(String::as_str)
            .filter(|t| t.starts_with('@'))
            .collect();
        let weighted_hits = qconcepts
            .iter()
            .filter(|&&c| name_concepts.contains(c) && is_name_weighted_concept(c))
            .count();
        score += 3.0 * (weighted_hits as f64);

        if exact_lookup_name.as_deref() == Some(doc.name.as_str()) {
            score += 100.0;
        } else if lname.contains(&qlower) {
            score += 12.0;
        }
        if score > 0.0 {
            if !ns_filter.is_empty() && doc.ns == ns_filter {
                score += 2.0;
            }
            scored.push(ScoredRow {
                neg_score: -score,
                position: position as isize,
                name: doc.name.clone(),
                tool: doc.tool,
                ns: doc.ns.clone(),
            });
        }
    }

    scored.sort_by(|a, b| {
        a.neg_score
            .total_cmp(&b.neg_score)
            .then_with(|| a.position.cmp(&b.position))
            .then_with(|| a.name.cmp(&b.name))
    });

    if let Some(ref exact) = exact_lookup_name {
        scored.retain(|row| &row.name == exact);
    }
    if !already_disclosed_name.is_empty()
        && !scored.iter().any(|row| row.name == already_disclosed_name)
    {
        if let Some(disclosed_tool) = indexed_catalog.get(&already_disclosed_name) {
            let ns = ns_of(&already_disclosed_name);
            scored.insert(
                0,
                ScoredRow {
                    neg_score: -100.0,
                    position: -1,
                    name: already_disclosed_name.clone(),
                    tool: disclosed_tool,
                    ns,
                },
            );
        }
    }

    let page_end = (offset + wanted).min(scored.len());
    let page_slice = if offset < scored.len() {
        &scored[offset..page_end]
    } else {
        &[]
    };

    let mut items: Vec<Value> = Vec::with_capacity(page_slice.len());
    for row in page_slice {
        let owned_tool;
        let tool_ref: &Value = if row.name == "run_command" {
            let proj =
                project_background_tool_guidance(std::slice::from_ref(row.tool), req.catalog);
            owned_tool = proj.into_iter().next().unwrap_or_else(|| row.tool.clone());
            &owned_tool
        } else {
            row.tool
        };
        let fn_obj = tool_ref
            .get("function")
            .and_then(Value::as_object)
            .or_else(|| tool_ref.as_object());
        let raw_contract = req
            .contract_documents_by_name
            .get(&row.name)
            .and_then(Value::as_object);
        let projected_contract_val = if row.name == "run_command" {
            raw_contract
                .map(|c| project_background_search_document(&Value::Object(c.clone()), req.catalog))
        } else {
            None
        };
        let contract = projected_contract_val
            .as_ref()
            .and_then(Value::as_object)
            .or(raw_contract);
        let detailed = exact_lookup_name.as_deref() == Some(row.name.as_str());
        let desc = fn_obj
            .and_then(|f| f.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let summary = bounded_summary(desc, 240);
        let arguments_schema = contract
            .and_then(|c| c.get("arguments_schema"))
            .filter(|v| !v.is_null() && !v.as_object().is_some_and(Map::is_empty))
            .or_else(|| {
                fn_obj
                    .and_then(|f| f.get("parameters"))
                    .filter(|v| !v.is_null() && !v.as_object().is_some_and(Map::is_empty))
            })
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

        let score_rounded = ((-row.neg_score) * 1_000_000.0).round() / 1_000_000.0;
        let mut item = Map::new();
        item.insert("name".into(), Value::String(row.name.clone()));
        item.insert("namespace".into(), Value::String(row.ns.clone()));
        item.insert("summary".into(), Value::String(summary.clone()));
        item.insert(
            "arguments_schema".into(),
            if detailed {
                arguments_schema
            } else {
                compact_arguments_schema(&arguments_schema, false, 0)
            },
        );
        item.insert("score".into(), json!(score_rounded));
        item.insert(
            "detail_level".into(),
            Value::String((if detailed { "exact" } else { "compact" }).into()),
        );

        let declared = contract
            .and_then(|c| c.get("decoded_result_schema"))
            .or_else(|| tool_ref.get("decoded_result_schema"));
        if detailed {
            if let Some(decl_val) = declared.filter(|v| !v.is_null()) {
                if let Ok(cloned) = clone_decoded_result_schema(decl_val) {
                    item.insert("decoded_result_schema".into(), cloned);
                }
            }
        }
        if let Some(cm) = contract {
            item.insert(
                "contract_version".into(),
                cm.get("contractVersion").cloned().unwrap_or(Value::Null),
            );
            item.insert(
                "permission".into(),
                cm.get("permission").cloned().unwrap_or(Value::Null),
            );
            item.insert(
                "idempotency".into(),
                cm.get("idempotency").cloned().unwrap_or(Value::Null),
            );
            item.insert(
                "ptc_eligible".into(),
                Value::Bool(
                    cm.get("ptcEligible")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            );
            if detailed {
                let help_src = cm
                    .get("help")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&summary);
                item.insert(
                    "help".into(),
                    Value::String(bounded_summary(help_src, 1200)),
                );
                let errs = compact_contract_errors(cm.get("errors"));
                if !errs.is_empty() {
                    item.insert("errors".into(), Value::Array(errs));
                }
            }
        }
        items.push(Value::Object(item));
    }

    let mut next_offset = offset + items.len();
    let mut notice = search_notice(
        &missing_name,
        &hint_ns,
        &already_visible_name,
        &already_disclosed_name,
        req.execution_gateway,
    );
    let mut out = Map::new();
    out.insert("status".into(), Value::String("ok".into()));
    out.insert("query".into(), Value::String(query_text.to_string()));
    out.insert(
        "namespace".into(),
        if ns_filter.is_empty() {
            Value::Null
        } else {
            Value::String(ns_filter.clone())
        },
    );
    out.insert("items".into(), Value::Array(items));
    out.insert(
        "execute_with".into(),
        Value::String(req.execution_gateway.to_string()),
    );
    if wants_ptc_program_manual(&qlower) {
        out.insert(
            "program_manual".into(),
            Value::String(crate::tools_catalog::gateway_schema::PTC_PROGRAM_MANUAL.to_owned()),
        );
    }
    out.insert(
        "next_cursor".into(),
        if next_offset < scored.len() {
            Value::String(cursor_encode(next_offset))
        } else {
            Value::Null
        },
    );
    out.insert("total".into(), Value::Number(scored.len().into()));

    if !missing_name.is_empty() {
        out.insert("missing_name".into(), Value::String(missing_name));
    }
    if !already_visible_name.is_empty() {
        out.insert(
            "already_visible".into(),
            Value::String(already_visible_name.clone()),
        );
    }
    if !already_disclosed_name.is_empty() {
        out.insert(
            "already_disclosed".into(),
            Value::String(already_disclosed_name.clone()),
        );
    }
    if scored.is_empty() && !disclosed_name_set.is_empty() {
        notice.push_str(&disclosed_omitted_hint(req.execution_gateway));
    }
    if !legacy_lookup_name.is_empty() {
        if let Some(ref exact) = exact_lookup_name {
            out.insert("resolved_name".into(), Value::String(exact.clone()));
            if already_visible_name.is_empty() {
                notice = format!(
                    "Legacy tool name '{legacy_lookup_name}' resolves to canonical '{exact}'. Use the canonical name with {}. {}",
                    req.execution_gateway,
                    search_execution_notice(req.execution_gateway)
                );
            }
        }
    }
    if !suffix_lookup_name.is_empty()
        && already_visible_name.is_empty()
        && already_disclosed_name.is_empty()
        && hint_ns.is_empty()
    {
        if let Some(ref exact) = exact_lookup_name {
            out.insert("resolved_name".into(), Value::String(exact.clone()));
            notice = format!(
                "Short name '{suffix_lookup_name}' uniquely matches '{exact}' in this task's catalog. {}",
                search_execution_notice(req.execution_gateway)
            );
        }
    }
    if !ambiguous_suffix_names.is_empty() {
        let amb: Vec<Value> = ambiguous_suffix_names
            .iter()
            .take(8)
            .cloned()
            .map(Value::String)
            .collect();
        out.insert("ambiguous_names".into(), Value::Array(amb));
        notice =
            ambiguous_suffix_notice(query_text, &ambiguous_suffix_names, req.execution_gateway);
    }

    let original_notice = notice.clone();
    out.insert("notice".into(), Value::String(notice));
    let init_len = out
        .get("items")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    out.insert("items_returned".into(), Value::Number(init_len.into()));

    loop {
        let current_len = out
            .get("items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if current_len == 0 {
            break;
        }
        let serialized_chars = dump_python_json(&Value::Object(out.clone()), false, false)
            .chars()
            .count();
        if serialized_chars <= LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS {
            break;
        }
        let Some(removed) = out
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .and_then(Vec::pop)
        else {
            break;
        };
        let removed_name = removed.get("name").and_then(Value::as_str).unwrap_or("");
        if exact_lookup_name.as_deref() == Some(removed_name) {
            return json!({
                "status": "error",
                "error": {
                    "code": "arguments_schema_too_large",
                    "message": "The complete argument schema exceeds the discovery page budget; no partial schema was returned.",
                    "tool": removed_name,
                    "max_chars": LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS,
                },
            });
        }
        let returned = out
            .get("items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        next_offset = offset + returned;
        out.insert("items_returned".into(), Value::Number(returned.into()));
        out.insert(
            "next_cursor".into(),
            if next_offset < scored.len() {
                Value::String(cursor_encode(next_offset))
            } else {
                Value::Null
            },
        );
        out.insert("truncated_for_budget".into(), Value::Bool(true));
        out.insert(
            "notice".into(),
            Value::String(format!(
                "{original_notice} The result page hit its bounded output budget; continue with next_cursor if another candidate is needed."
            )),
        );
    }

    Value::Object(out)
}

// ── Call Resolution & Normalization ──────────────────────────────────────

pub fn resolve_catalog_name_detail(
    raw_name: &str,
    catalog: &[Value],
    namespace_by_name: &Map<String, Value>,
    unavailable: Option<&Map<String, Value>>,
    curated_alias: Option<(&str, &str)>, // (resolved, kind)
    fuzzy_scores: &[(String, f64)],
) -> (Option<String>, Option<Value>, Option<Value>) {
    let attempted = raw_name.trim();
    let index = catalog_index(catalog);
    if index.contains_key(attempted) {
        return (Some(attempted.to_string()), None, None);
    }
    if attempted.is_empty() {
        return (
            None,
            Some(json!({
                "code": "missing_tool_name",
                "message": "Each call requires a tool name.",
                "retry_hint": "Copy an exact name returned by search_tools.",
            })),
            None,
        );
    }
    if let Some(unavail) = unavailable {
        return (
            None,
            Some(json!({
                "code": "environment_capability_missing",
                "message": unavail.get("message").cloned().unwrap_or(Value::Null),
                "missing_capabilities": unavail.get("missing_capabilities").cloned().unwrap_or(Value::Null),
                "retry_hint": unavail.get("recovery_hint").cloned().unwrap_or(Value::Null),
            })),
            None,
        );
    }

    let mut candidates: HashSet<String> = HashSet::new();
    for sep in ["::", "/", "."] {
        if let Some((ns, tail)) = attempted.rsplit_once(sep) {
            let ns_low = ns.to_lowercase();
            for name in index.keys() {
                if name == tail {
                    let known_ns = namespace_by_name
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase();
                    if known_ns == ns_low {
                        candidates.insert(name.clone());
                    }
                }
            }
        }
    }
    let attempted_low = attempted.to_lowercase();
    let casefold: Vec<String> = index
        .keys()
        .filter(|name| name.to_lowercase() == attempted_low)
        .cloned()
        .collect();
    for cf in &casefold {
        candidates.insert(cf.clone());
    }
    if candidates.len() == 1 {
        if let Some(resolved) = candidates.into_iter().next() {
            let kind = if casefold.contains(&resolved) {
                "casefold_tool_name"
            } else {
                "namespace_tool_name"
            };
            return (
                Some(resolved.clone()),
                None,
                Some(json!({
                    "path": "$.name",
                    "kind": kind,
                    "before": attempted,
                    "after": resolved,
                })),
            );
        }
    } else if candidates.len() > 1 {
        let mut sorted: Vec<String> = candidates.into_iter().collect();
        sorted.sort();
        return (
            None,
            Some(json!({
                "code": "ambiguous_tool_name",
                "message": format!("Tool name '{attempted}' is ambiguous."),
                "candidates": sorted,
                "retry_hint": "Retry with one exact candidate name.",
            })),
            None,
        );
    }

    if let Some((resolved, kind)) = curated_alias {
        if !kind.is_empty() && index.contains_key(resolved) {
            return (
                Some(resolved.to_string()),
                None,
                Some(json!({
                    "path": "$.name",
                    "kind": format!("{kind}_tool_name"),
                    "before": attempted,
                    "after": resolved,
                })),
            );
        }
    }

    let mut mcp_tail_matches: Vec<String> = index
        .keys()
        .filter(|name| mcp_tail_name(name).to_lowercase() == attempted_low)
        .cloned()
        .collect();
    mcp_tail_matches.sort();
    if mcp_tail_matches.len() == 1 {
        let resolved = mcp_tail_matches.remove(0);
        return (
            Some(resolved.clone()),
            None,
            Some(json!({
                "path": "$.name",
                "kind": "mcp_short_tool_name",
                "before": attempted,
                "after": resolved,
            })),
        );
    }
    if mcp_tail_matches.len() > 1 {
        let top8: Vec<String> = mcp_tail_matches.into_iter().take(8).collect();
        return (
            None,
            Some(json!({
                "code": "ambiguous_tool_name",
                "message": format!("Tool name '{attempted}' is ambiguous."),
                "candidates": top8,
                "retry_hint": "Retry with one exact candidate name.",
            })),
            None,
        );
    }

    let mut scored: Vec<(String, f64)> = fuzzy_scores.to_vec();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_score = scored.first().map_or(0.0, |r| r.1);
    let runner_up = scored.get(1).map_or(0.0, |r| r.1);
    let margin = top_score - runner_up;
    if !scored.is_empty() && top_score >= 0.90 && margin >= 0.15 {
        let resolved = scored[0].0.clone();
        return (
            Some(resolved.clone()),
            None,
            Some(json!({
                "path": "$.name",
                "kind": "fuzzy_tool_name",
                "before": attempted,
                "after": resolved,
                "confidence": (top_score * 1_000_000.0).round() / 1_000_000.0,
                "margin": (margin * 1_000_000.0).round() / 1_000_000.0,
            })),
        );
    }
    let suggestions: Vec<Value> = scored
        .into_iter()
        .take(3)
        .filter(|(_, s)| *s >= 0.45)
        .map(|(n, s)| {
            json!({
                "name": n,
                "score": (s * 1_000_000.0).round() / 1_000_000.0,
            })
        })
        .collect();
    (
        None,
        Some(json!({
            "code": "tool_not_enabled",
            "message": format!("Tool '{attempted}' is not enabled or not unambiguous."),
            "candidates": suggestions,
            "retry_hint": "Retry with an exact candidate name, or call search_tools with the intended capability.",
        })),
        None,
    )
}

fn missing_required_keys(value: &Map<String, Value>, schema: &Map<String, Value>) -> Vec<String> {
    let Some(req) = schema.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    req.iter()
        .filter_map(|item| {
            let key = match item {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            match value.get(&key) {
                None | Some(Value::Null) => Some(key),
                Some(_) => None,
            }
        })
        .collect()
}

fn promote_batch_item_fields(
    item: &Map<String, Value>,
    item_schema: &Map<String, Value>,
    batch_source: &Map<String, Value>,
    item_path: &str,
    repairs: &mut Vec<Value>,
) -> Map<String, Value> {
    let mut out = item.clone();
    let props = item_schema.get("properties").and_then(Value::as_object);
    for key in missing_required_keys(item, item_schema) {
        let Some(candidate) = batch_source.get(&key).and_then(Value::as_str) else {
            continue;
        };
        let is_str_prop = props
            .and_then(|p| p.get(&key))
            .and_then(Value::as_object)
            .and_then(|pm| pm.get("type"))
            .and_then(Value::as_str)
            == Some("string");
        if !is_str_prop {
            continue;
        }
        out.insert(key.clone(), Value::String(candidate.to_string()));
        repairs.push(json!({
            "path": format!("{item_path}.{key}"),
            "kind": "batch_item_promote",
            "before": Value::Null,
            "after": candidate,
            "source": format!("$.arguments.{key}"),
        }));
    }
    out
}

pub(crate) fn normalize_batch_array(
    items: &[Value],
    item_schema: &Map<String, Value>,
    path: &str,
    repairs: &mut Vec<Value>,
    source_arguments: &Map<String, Value>,
) -> Result<Vec<Value>, Value> {
    let Some(item_props) = item_schema.get("properties").and_then(Value::as_object) else {
        return Ok(items.to_vec());
    };
    if item_props.is_empty() {
        return Ok(items.to_vec());
    }
    let required: Vec<String> = item_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|k| {
                    k.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| k.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    if required.is_empty() {
        return Ok(items.to_vec());
    }
    let mut normalized = Vec::with_capacity(items.len());
    let mut dropped = 0usize;
    for (index, item) in items.iter().enumerate() {
        if let Some(im) = item.as_object() {
            let promoted = promote_batch_item_fields(
                im,
                item_schema,
                source_arguments,
                &format!("{path}[{index}]"),
                repairs,
            );
            if !missing_required_keys(&promoted, item_schema).is_empty() {
                dropped += 1;
                repairs.push(json!({
                    "path": format!("{path}[{index}]"),
                    "kind": "drop_invalid_batch_item",
                    "before": Value::Object(promoted),
                    "after": Value::Null,
                }));
                continue;
            }
            normalized.push(Value::Object(promoted));
        } else {
            normalized.push(item.clone());
        }
    }
    if normalized.is_empty() && dropped > 0 {
        return Err(json!({
            "code": "missing_required_arguments",
            "path": path,
            "missing": required,
            "message": format!(
                "All batch entries are missing required arguments: {}",
                required.join(", ")
            ),
            "retry_hint": "Provide each missing argument and retry.",
        }));
    }
    Ok(normalized)
}

fn python_actual_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub fn normalize_schema_value(
    value: &Value,
    schema: &Value,
    path: &str,
    repairs: &mut Vec<Value>,
    source_arguments: Option<&Map<String, Value>>,
) -> Result<Value, Value> {
    let Some(schema_map) = schema.as_object() else {
        return Ok(value.clone());
    };
    let types: Vec<String> = match schema_map.get("type") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![other.to_string()],
    };

    let mut current = value.clone();
    if !types.is_empty() && !types.iter().any(|t| matches_type(&current, t)) {
        let mut repaired = current.clone();
        let mut kind: Option<&str> = None;
        if let Some(s) = current.as_str() {
            let raw = s.trim();
            if types.iter().any(|t| t == "boolean")
                && (raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false"))
            {
                repaired = Value::Bool(raw.eq_ignore_ascii_case("true"));
                kind = Some("string_to_boolean");
            } else if types.iter().any(|t| t == "integer") && int_str_re().is_match(raw) {
                if let Ok(n) = raw.parse::<i64>() {
                    repaired = Value::Number(n.into());
                    kind = Some("string_to_integer");
                }
            } else if types.iter().any(|t| t == "number") && float_str_re().is_match(raw) {
                if let Ok(f) = raw.parse::<f64>() {
                    if let Some(num) = serde_json::Number::from_f64(f) {
                        repaired = Value::Number(num);
                        kind = Some("string_to_number");
                    }
                }
            } else if types.iter().any(|t| t == "object" || t == "array")
                && (raw.starts_with('{') || raw.starts_with('['))
            {
                if let Ok(candidate) = serde_json::from_str::<Value>(raw) {
                    if types.iter().any(|t| matches_type(&candidate, t)) {
                        repaired = candidate;
                        kind = Some("json_string_to_value");
                    }
                }
            } else if types.iter().any(|t| t == "array") {
                repaired = Value::Array(vec![current.clone()]);
                kind = Some("scalar_to_array");
            }
        } else if types.iter().any(|t| t == "array") && !current.is_null() {
            repaired = Value::Array(vec![current.clone()]);
            kind = Some("scalar_to_array");
        }
        if let Some(k) = kind {
            repairs.push(json!({
                "path": path,
                "kind": k,
                "before": current,
                "after": repaired,
            }));
            current = repaired;
        }
        if !types.iter().any(|t| matches_type(&current, t)) {
            return Err(json!({
                "code": "invalid_argument_type",
                "path": path,
                "expected": types,
                "actual": python_actual_type_name(&current),
                "message": format!(
                    "Invalid type at {path}: expected {}, got {}.",
                    types.join(" | "),
                    json_type_name(&current)
                ),
                "retry_hint": "Match the returned arguments_schema and retry.",
            }));
        }
    }

    if let Some(obj) = current.as_object() {
        let props = schema_map.get("properties").and_then(Value::as_object);
        let mut out = obj.clone();
        if let Some(pm) = props {
            for (key, child_schema) in pm {
                if !out.contains_key(key) {
                    if let Some(default_val) =
                        child_schema.as_object().and_then(|c| c.get("default"))
                    {
                        out.insert(key.clone(), default_val.clone());
                        repairs.push(json!({
                            "path": format!("{path}.{key}"),
                            "kind": "schema_default",
                            "before": Value::Null,
                            "after": default_val,
                        }));
                    }
                }
            }
        }
        let missing = missing_required_keys(&out, schema_map);
        if !missing.is_empty() {
            return Err(json!({
                "code": "missing_required_arguments",
                "path": path,
                "missing": missing,
                "message": format!("Missing required arguments: {}", missing.join(", ")),
                "retry_hint": "Provide each missing argument and retry.",
            }));
        }
        if let Some(pm) = props {
            for (key, child_schema) in pm {
                if let Some(existing) = out.get(key).cloned() {
                    let norm_child = normalize_schema_value(
                        &existing,
                        child_schema,
                        &format!("{path}.{key}"),
                        repairs,
                        source_arguments,
                    )?;
                    out.insert(key.clone(), norm_child);
                }
            }
        }
        if schema_map.get("additionalProperties") == Some(&Value::Bool(false)) {
            let mut extras: Vec<String> = out
                .keys()
                .filter(|k| !props.is_some_and(|p| p.contains_key(*k)))
                .cloned()
                .collect();
            extras.sort();
            if !extras.is_empty() {
                return Err(json!({
                    "code": "unknown_arguments",
                    "path": path,
                    "arguments": extras,
                    "message": format!("Unknown arguments: {}", extras.join(", ")),
                    "retry_hint": "Remove unknown arguments and retry.",
                }));
            }
        }
        current = Value::Object(out);
    } else if let Some(arr) = current.as_array() {
        if let Some(item_schema) = schema_map.get("items").and_then(Value::as_object) {
            let working = if let Some(src_args) = source_arguments {
                if path.rsplit_once('.').map(|(p, _)| p) == Some("$.arguments") {
                    normalize_batch_array(arr, item_schema, path, repairs, src_args)?
                } else {
                    arr.clone()
                }
            } else {
                arr.clone()
            };
            let item_schema_val = Value::Object(item_schema.clone());
            let mut norm_arr = Vec::with_capacity(working.len());
            for (i, item) in working.iter().enumerate() {
                norm_arr.push(normalize_schema_value(
                    item,
                    &item_schema_val,
                    &format!("{path}[{i}]"),
                    repairs,
                    None,
                )?);
            }
            current = Value::Array(norm_arr);
        }
    }

    if let Some(allowed) = schema_map.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|c| c == &current) {
            let casefold: Vec<&Value> = match current.as_str() {
                Some(cur_s) => {
                    let cur_low = cur_s.to_lowercase();
                    allowed
                        .iter()
                        .filter(|c| c.as_str().is_some_and(|cs| cs.to_lowercase() == cur_low))
                        .collect()
                }
                None => Vec::new(),
            };
            if casefold.len() == 1 {
                let repaired = casefold[0].clone();
                repairs.push(json!({
                    "path": path,
                    "kind": "casefold_enum",
                    "before": current,
                    "after": repaired,
                }));
                current = repaired;
            } else {
                return Err(json!({
                    "code": "invalid_argument_value",
                    "path": path,
                    "allowed": allowed,
                    "actual": current,
                    "message": format!("Invalid value at {path}."),
                    "retry_hint": "Use one exact value from allowed.",
                }));
            }
        }
    }

    Ok(current)
}

pub fn normalize_unified_execute_payload(payload: &Value) -> ToolsResult<Value> {
    let mut working: Map<String, Value> = match payload {
        Value::String(s) => Map::from_iter([("input".into(), Value::String(s.clone()))]),
        Value::Object(map) => map.clone(),
        _ => {
            return Err(ToolsError::value_error(
                "execute input must be an object or raw text",
            ));
        }
    };
    if working.contains_key("input") {
        let Some(text) = (working.len() == 1)
            .then(|| {
                working
                    .get("input")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .flatten()
        else {
            return Err(ToolsError::value_error(
                "input must be non-empty text and cannot be combined with calls or execution",
            ));
        };
        let stripped = text.trim_start();
        if stripped.starts_with('{') {
            match parse_exact_json(&text) {
                Err(_) => {
                    if json_obj_prefix_re().is_match(stripped) {
                        return Err(ToolsError::value_error("invalid JSON batch"));
                    }
                    return Ok(json!({"program": text}));
                }
                Ok(parsed) => {
                    if parsed.as_object().is_some()
                        && (parsed.contains_key("calls") || parsed.contains_key("execution"))
                    {
                        if let Value::Object(map) = parsed.to_serde_value() {
                            working = map;
                        } else {
                            return Err(ToolsError::value_error("invalid JSON batch"));
                        }
                    } else {
                        return Ok(json!({"program": text}));
                    }
                }
            }
        } else {
            return Ok(json!({"program": text}));
        }
    }

    let obj = &working;
    let has_unknown = obj.keys().any(|k| k != "calls" && k != "execution");
    if has_unknown || !obj.contains_key("calls") {
        return Err(ToolsError::value_error(
            "JSON batch requires calls and optional execution only",
        ));
    }
    let Some(calls) = obj.get("calls").and_then(Value::as_array) else {
        return Err(ToolsError::value_error(
            "calls must be a non-empty array of at most 16 calls",
        ));
    };
    if calls.is_empty() || calls.len() > 16 {
        return Err(ToolsError::value_error(
            "calls must be a non-empty array of at most 16 calls",
        ));
    }
    for call in calls {
        let Some(cm) = call.as_object() else {
            return Err(ToolsError::value_error(
                "each call requires an exact name and object arguments",
            ));
        };
        let extra = cm
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "arguments" | "call_id"));
        let name_ok = cm
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let args_ok = cm.get("arguments").is_some_and(Value::is_object);
        let id_ok = cm.get("call_id").is_none_or(Value::is_string);
        if extra || !name_ok || !args_ok || !id_ok {
            return Err(ToolsError::value_error(
                "each call requires an exact name and object arguments",
            ));
        }
    }
    if let Some(exec) = obj.get("execution") {
        if !matches!(exec.as_str(), Some("auto" | "parallel" | "sequential")) {
            return Err(ToolsError::value_error(
                "execution must be auto, parallel, or sequential",
            ));
        }
    }
    Ok(Value::Object(working))
}

/// Complete post-repair normalization of one gateway call (schema coercion,
/// document bounds clamping, display-text warnings, contract validation,
/// and deterministic `gw_` call_id synthesis).
#[allow(clippy::too_many_arguments)]
pub fn finalize_gateway_call(
    name: &str,
    raw_args: &Value,
    decoded_args: &Value,
    initial_repairs: &[Value],
    catalog: &[Value],
    contract_documents_by_name: Option<&Map<String, Value>>,
    gateway_call_id: &str,
    index: usize,
    source: &str,
    supplied_id: Option<&str>,
) -> (Option<Value>, Option<Value>) {
    let index_map = catalog_index(catalog);
    let params = index_map
        .get(name)
        .and_then(|tool| {
            let fn_obj = tool
                .get("function")
                .and_then(Value::as_object)
                .or_else(|| tool.as_object());
            fn_obj
                .and_then(|f| f.get("parameters"))
                .filter(|p| p.is_object())
        })
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

    let mut repairs: Vec<Value> = initial_repairs.to_vec();
    let mut args = match normalize_schema_value(
        raw_args,
        &params,
        "$.arguments",
        &mut repairs,
        raw_args.as_object(),
    ) {
        Ok(a) => a,
        Err(mut detail) => {
            if let Some(dm) = detail.as_object_mut() {
                dm.insert("index".into(), Value::Number(index.into()));
                dm.insert("name".into(), Value::String(name.to_string()));
            }
            return (None, Some(detail));
        }
    };

    let (clamped, clamp_log, _) =
        clamp_tool_arguments_from_documents(contract_documents_by_name, name, &args);
    args = clamped;
    for (p, k) in clamp_log {
        repairs.push(json!({"path": p, "kind": k}));
    }

    for repair in &mut repairs {
        if let Some(rm) = repair.as_object_mut() {
            if rm.get("kind").and_then(Value::as_str) == Some("truncate_max_length") {
                let path = rm
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let key = path.strip_prefix("$.").unwrap_or("");
                let before = decoded_args
                    .as_object()
                    .and_then(|m| m.get(key))
                    .and_then(Value::as_str);
                let after = args
                    .as_object()
                    .and_then(|m| m.get(key))
                    .and_then(Value::as_str);
                rm.insert(
                    "message".into(),
                    Value::String(display_text_warning(&path, before, after)),
                );
            }
        }
    }

    let before_contract = args.clone();
    match validate_tool_arguments_from_documents(contract_documents_by_name, name, &args) {
        Ok(validated) => {
            args = validated;
            if args != before_contract {
                let mut added: Vec<String> = Vec::new();
                if let (Some(after_m), Some(before_m)) =
                    (args.as_object(), before_contract.as_object())
                {
                    for k in after_m.keys() {
                        if !before_m.contains_key(k) {
                            added.push(k.clone());
                        }
                    }
                    added.sort();
                }
                if added.is_empty() {
                    repairs.push(json!({"path": "$.arguments", "kind": "contract_default"}));
                } else {
                    for k in added {
                        repairs.push(json!({
                            "path": format!("$.arguments.{k}"),
                            "kind": "contract_default",
                        }));
                    }
                }
            }
        }
        Err(err) => {
            let next_act = err.next_action.clone().unwrap_or_default();
            let detail = json!({
                "code": err.code.as_deref().unwrap_or("invalid_arguments"),
                "message": err.message,
                "path": err.path.as_deref().unwrap_or("$"),
                "retryable": err.retryable.unwrap_or(true),
                "nextAction": next_act,
                "retry_hint": next_act,
                "index": index,
                "name": name,
            });
            return (None, Some(detail));
        }
    }

    let call_id = match supplied_id.filter(|s| !s.is_empty()) {
        Some(sid) => sid.to_string(),
        None => {
            let canonical_arr = json!([gateway_call_id, index, name, args]);
            let canonical = dump_python_json(&canonical_arr, false, true);
            let mut hasher = Sha256::new();
            hasher.update(canonical.as_bytes());
            let hex_digest = hex::encode(hasher.finalize());
            format!("gw_{}", &hex_digest[..20])
        }
    };

    let args_json = dump_python_json(&args, false, false);
    (
        Some(json!({
            "id": call_id,
            "type": "function",
            "source": source,
            "function": {
                "name": name,
                "arguments": args_json,
            },
            "_normalized_arguments": args,
            "_normalization_repairs": repairs,
        })),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_search_ranks_exact_and_concept_matches() {
        let catalog = vec![
            json!({
                "type": "function",
                "function": {
                    "name": "search_files",
                    "description": "Search regex occurrences and symbol references in code files",
                    "parameters": {"type": "object", "properties": {"pattern": {"type": "string"}}, "required": ["pattern"]}
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "memory_search",
                    "description": "Recall past decisions and stored memories",
                    "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}
                }
            }),
        ];
        let empty_map = Map::new();
        let empty_set = HashSet::new();
        let req = SearchRequest {
            catalog: &catalog,
            query: "recall previous decision",
            namespace: "",
            limit: Some(5),
            cursor: "",
            namespace_by_name: &empty_map,
            search_text_by_name: &empty_map,
            contract_documents_by_name: &empty_map,
            visible_names: &empty_set,
            disclosed_names: &empty_set,
            execution_gateway: EXECUTE_NAME,
            pre_resolved_alias: None,
        };
        let res = search_executable_catalog(&req);
        assert_eq!(res["status"], "ok");
        assert_eq!(res["items"][0]["name"], "memory_search");
    }

    #[test]
    fn unified_execute_rejects_duplicate_keys_and_classifies_program() {
        let dup_err = normalize_unified_execute_payload(&json!({
            "input": "{\"calls\":[],\"calls\":[]}"
        }))
        .unwrap_err();
        assert_eq!(dup_err.error_type, "ValueError");
        assert_eq!(dup_err.message, "invalid JSON batch");
        let prog = normalize_unified_execute_payload(&json!({"input": "return 1 + 2;"})).unwrap();
        assert_eq!(prog["program"], "return 1 + 2;");
        let batch = normalize_unified_execute_payload(&json!({
            "input": "{\"calls\":[{\"name\":\"read_files\",\"arguments\":{\"path\":\"a.py\"}}]}"
        }))
        .unwrap();
        assert_eq!(batch["calls"][0]["name"], "read_files");
    }
}
