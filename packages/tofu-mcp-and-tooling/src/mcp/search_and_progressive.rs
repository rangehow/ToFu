//! MCP tool search (fingerprinting, term tokenization, postings, scoring, phrase boosts,
//! bundle/dependency expansion) and retired progressive wrapper search/compaction.

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::mcp::types_and_transport::{parse_namespaced_name, py_str, py_truthy, write_py_json};

const DEFAULT_ACTIVE_LIMIT: i64 = 8;
const MAX_DEPENDENCY_DEPTH: usize = 8;
const READ_ONLY_RISKS: &[&str] = &["none", "read", "read-only", "readonly"];
const META_KEYS: &[&str] = &[
    "bundle",
    "requires",
    "profiles",
    "intents",
    "aliases",
    "risk",
    "schemaHash",
    "catalogVersion",
];

const MCP_READ_TOOL_NAME: &str = "call_mcp_read_tool";
const MCP_WRITE_TOOL_NAME: &str = "call_mcp_write_tool";
const MAX_SEARCH_RESULTS: i64 = 8;
const SEARCH_MAX_RESULT_CHARS: usize = 24_000;
const SCHEMA_DESC_MAX: usize = 180;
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

pub fn py_casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            'ß' => out.push_str("ss"),
            'ẞ' => out.push_str("ss"),
            'İ' => out.push_str("i\u{307}"),
            'ı' => out.push('ı'),
            'ſ' => out.push('s'),
            'µ' => out.push('μ'),
            'ς' => out.push('σ'),
            other => {
                for lc in other.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn latin_term_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '_' | '.' | '-' | '\u{130}' | '\u{131}' | '\u{17f}' | '\u{212a}'
        )
}

pub fn iter_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let word = if latin_term_char(ch) {
            let start = i;
            while i < chars.len() && latin_term_char(chars[i]) {
                i += 1;
            }
            chars[start..i].iter().collect::<String>()
        } else if ('\u{3400}'..='\u{9fff}').contains(&ch) {
            i += 1;
            ch.to_string()
        } else {
            i += 1;
            continue;
        };
        let word = py_casefold(&word);
        terms.push(word.clone());
        for part in word.split(['_', '.', '/', ':', '-']) {
            if !part.is_empty() && part != word {
                terms.push(part.to_owned());
            }
        }
    }
    terms
}

pub fn query_profile(text: &str) -> (IndexMap<String, usize>, String) {
    let mut counts: IndexMap<String, usize> = IndexMap::new();
    let mut digest = Sha256::new();
    for term in iter_terms(text) {
        digest.update((term.len() as u32).to_be_bytes());
        digest.update(term.as_bytes());
        *counts.entry(term).or_insert(0) += 1;
    }
    (counts, hex::encode(digest.finalize()))
}

fn str_or_empty(v: Option<&Value>) -> String {
    if py_truthy(v) {
        v.map(py_str).unwrap_or_default()
    } else {
        String::new()
    }
}

fn first_truthy(vals: &[Option<&Value>]) -> String {
    vals.iter()
        .find(|v| py_truthy(**v))
        .and_then(|v| v.map(py_str))
        .unwrap_or_default()
}

fn string_list(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![s.clone()]
            }
        }
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|item| !str_or_empty(Some(item)).trim().is_empty())
            .map(py_str)
            .collect(),
        _ => Vec::new(),
    }
}

fn normalized_meta(val: Option<&Value>) -> Map<String, Value> {
    let Some(m) = val.and_then(Value::as_object) else {
        return Map::new();
    };
    let mut out = Map::new();
    for &k in META_KEYS {
        if let Some(v) = m.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    out
}

pub fn canonical_schema_hash(schema: &Value) -> String {
    let payload = if schema.is_object() {
        schema.clone()
    } else {
        json!({})
    };
    let mut compact = String::new();
    write_py_json(&payload, true, &mut compact);
    format!("sha256:{}", hex::encode(Sha256::digest(compact.as_bytes())))
}

fn risk_fallback_priority(risk: &str) -> u8 {
    let norm = py_casefold(risk.trim());
    if READ_ONLY_RISKS.contains(&norm.as_str()) {
        0
    } else if norm.is_empty() {
        1
    } else {
        2
    }
}

// ── Tool Search RPC Ops ─────────────────────────────────────────────────────

pub fn op_canonical_schema_hash(payload: &Value) -> RpcResult<Value> {
    let schema = payload.get("schema").unwrap_or(&Value::Null);
    Ok(Value::String(canonical_schema_hash(schema)))
}

pub fn op_iter_terms(payload: &Value) -> RpcResult<Value> {
    let text = str_or_empty(payload.get("value"));
    Ok(json!(iter_terms(&text)))
}

pub fn op_query_profile(payload: &Value) -> RpcResult<Value> {
    let text = str_or_empty(payload.get("value"));
    let (counts, digest_hex) = query_profile(&text);
    let mut cmap = Map::new();
    for (k, v) in counts {
        cmap.insert(k, json!(v));
    }
    Ok(json!({"counts": cmap, "digest_hex": digest_hex}))
}

pub fn op_selection_scope_id(payload: &Value) -> RpcResult<Value> {
    let storage_free = match payload.get("storage_free") {
        Some(Value::Bool(b)) => *b,
        _ => {
            return Err(RpcError::value_error(
                "MCP selector lifetime must be explicit",
            ))
        }
    };
    let conv_id = if storage_free {
        String::new()
    } else {
        str_or_empty(payload.get("conv_id")).trim().to_owned()
    };
    if !conv_id.is_empty() {
        let owner = payload
            .get("owner_user_id")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .unwrap_or(0);
        return Ok(Value::String(format!("conversation:{owner}:{conv_id}")));
    }
    let task_id = {
        let raw = str_or_empty(payload.get("task_id"));
        if raw.is_empty() {
            "anonymous".to_owned()
        } else {
            raw
        }
    };
    Ok(Value::String(format!("task:{task_id}")))
}

fn mcp_name_from_call(val: &Value) -> String {
    let Some(obj) = val.as_object() else {
        return String::new();
    };
    let cand = if let Some(f) = obj.get("function").and_then(Value::as_object) {
        f.get("name")
    } else {
        obj.get("toolName")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| obj.get("tool_name").filter(|v| py_truthy(Some(v))))
            .or_else(|| obj.get("name"))
    };
    let name = str_or_empty(cand);
    if parse_namespaced_name(&name).is_some() {
        name
    } else {
        String::new()
    }
}

pub fn op_recent_conversation_tool_names(payload: &Value) -> RpcResult<Value> {
    let rows = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_ACTIVE_LIMIT);
    let wanted = (if limit == 0 {
        DEFAULT_ACTIVE_LIMIT
    } else {
        limit
    })
    .clamp(1, 8) as usize;
    let user_indexes: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            m.as_object()
                .filter(|o| o.get("role").and_then(Value::as_str) == Some("user"))
                .map(|_| i)
        })
        .collect();
    if user_indexes.len() < 2 {
        return Ok(Value::Array(Vec::new()));
    }
    let start = user_indexes[user_indexes.len() - 2] + 1;
    let stop = user_indexes[user_indexes.len() - 1];
    let mut names: Vec<String> = Vec::new();
    let mut add = |call: &Value| {
        let name = mcp_name_from_call(call);
        if !name.is_empty() && !names.contains(&name) && names.len() < wanted {
            names.push(name);
        }
    };
    for msg in &rows[start..stop] {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if let Some(arr) = mobj.get("toolRounds").and_then(Value::as_array) {
            for call in arr {
                add(call);
            }
        }
        if let Some(arr) = mobj.get("tool_calls").and_then(Value::as_array) {
            for call in arr {
                add(call);
            }
        }
        if let Some(arr) = mobj.get("apiRounds").and_then(Value::as_array) {
            for r in arr {
                if let Some(tcs) = r
                    .as_object()
                    .and_then(|o| o.get("toolCalls"))
                    .and_then(Value::as_array)
                {
                    for call in tcs {
                        add(call);
                    }
                }
            }
        }
        if let Some(arr) = mobj.get("content").and_then(Value::as_array) {
            for block in arr {
                if let Some(bobj) = block.as_object() {
                    if matches!(
                        bobj.get("type").and_then(Value::as_str),
                        Some("tool_use" | "function_call")
                    ) {
                        add(block);
                    }
                }
            }
        }
    }
    Ok(json!(names))
}

pub fn op_catalog_snapshot_fingerprint(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload
        .get("snapshot")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut rows: Vec<Value> = Vec::new();
    for row in snapshot {
        let Some(robj) = row.as_object() else {
            continue;
        };
        let fn_obj = robj
            .get("openai_def")
            .and_then(Value::as_object)
            .and_then(|d| d.get("function"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let meta = normalized_meta(robj.get("meta"));
        let schema_hash = if py_truthy(meta.get("schemaHash")) || py_truthy(robj.get("schema_hash"))
        {
            first_truthy(&[meta.get("schemaHash"), robj.get("schema_hash")])
        } else {
            canonical_schema_hash(&Value::Object(fn_obj.clone()))
        };
        rows.push(json!({
            "server": first_truthy(&[robj.get("server_id"), robj.get("server_name")]),
            "version": first_truthy(&[robj.get("catalog_version"), meta.get("catalogVersion")]),
            "name": first_truthy(&[fn_obj.get("name"), robj.get("namespaced_name")]),
            "schemaHash": schema_hash,
            "meta": meta,
            "description": str_or_empty(fn_obj.get("description")),
        }));
    }
    rows.sort_by(|a, b| {
        (a["server"].as_str(), a["name"].as_str()).cmp(&(b["server"].as_str(), b["name"].as_str()))
    });
    let mut compact = String::new();
    write_py_json(&Value::Array(rows), true, &mut compact);
    Ok(Value::String(hex::encode(Sha256::digest(
        compact.as_bytes(),
    ))))
}

pub fn op_catalog_search_text_by_name(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload
        .get("snapshot")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Map::new();
    for row in snapshot {
        let Some(robj) = row.as_object() else {
            continue;
        };
        let fn_obj = robj
            .get("openai_def")
            .and_then(Value::as_object)
            .and_then(|d| d.get("function"))
            .and_then(Value::as_object);
        let name = first_truthy(&[
            fn_obj.and_then(|f| f.get("name")),
            robj.get("namespaced_name"),
        ]);
        if name.is_empty() {
            continue;
        }
        let meta = robj.get("meta").and_then(Value::as_object);
        let server_id = if robj.contains_key("server_id") {
            robj.get("server_id")
        } else {
            robj.get("server_name")
        };
        let vals = [
            server_id,
            robj.get("server_name"),
            robj.get("tool_name"),
            robj.get("description"),
            meta.and_then(|m| m.get("bundle")),
            meta.and_then(|m| m.get("profiles")),
            meta.and_then(|m| m.get("intents")),
            meta.and_then(|m| m.get("aliases")),
        ];
        let text = vals
            .iter()
            .map(|v| match v {
                Some(Value::Array(arr)) => arr.iter().map(py_str).collect::<Vec<_>>().join(" "),
                other => str_or_empty(*other),
            })
            .collect::<Vec<_>>()
            .join(" ");
        out.insert(name, Value::String(text));
    }
    Ok(Value::Object(out))
}

pub fn op_build_catalog_index_data(payload: &Value) -> RpcResult<Value> {
    let snapshot = payload
        .get("snapshot")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut tools: Vec<Value> = Vec::new();
    let mut by_server_short: Vec<Value> = Vec::new();
    let mut postings: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();
    let mut max_query_boost_chars: usize = 0;

    for row in snapshot {
        let Some(robj) = row.as_object() else {
            continue;
        };
        let Some(definition) = robj.get("openai_def").filter(|d| d.is_object()) else {
            continue;
        };
        let fn_obj = definition
            .get("function")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let name = first_truthy(&[fn_obj.get("name"), robj.get("namespaced_name")]);
        let Some((server_id, short_name)) = parse_namespaced_name(&name) else {
            continue;
        };
        let meta = normalized_meta(robj.get("meta"));
        let description = first_truthy(&[fn_obj.get("description"), robj.get("description")]);
        let schema_hash = if py_truthy(meta.get("schemaHash")) || py_truthy(robj.get("schema_hash"))
        {
            first_truthy(&[meta.get("schemaHash"), robj.get("schema_hash")])
        } else {
            canonical_schema_hash(&Value::Object(fn_obj.clone()))
        };
        let version = first_truthy(&[robj.get("catalog_version"), meta.get("catalogVersion")]);
        let bundle = str_or_empty(meta.get("bundle"));
        let requires = string_list(meta.get("requires"));
        let profiles = string_list(meta.get("profiles"));
        let intents = string_list(meta.get("intents"));
        let aliases = string_list(meta.get("aliases"));
        let risk = str_or_empty(meta.get("risk"));

        let mut parts: Vec<String> = vec![
            name.clone(),
            short_name.clone(),
            server_id.clone(),
            description.clone(),
            bundle.clone(),
            risk.clone(),
        ];
        parts.extend(profiles.iter().cloned());
        parts.extend(intents.iter().cloned());
        parts.extend(aliases.iter().cloned());
        let search_text = parts.join(" ");

        let mut term_counts: HashMap<String, usize> = HashMap::new();
        for term in iter_terms(&search_text) {
            *term_counts.entry(term).or_insert(0) += 1;
        }
        for (term, freq) in term_counts {
            postings.entry(term).or_default().push((name.clone(), freq));
        }

        for candidate in std::iter::once(name.as_str())
            .chain(std::iter::once(short_name.as_str()))
            .chain(aliases.iter().map(String::as_str))
            .chain(intents.iter().map(String::as_str))
        {
            max_query_boost_chars =
                max_query_boost_chars.max(py_casefold(candidate).chars().count());
        }

        by_server_short.push(json!([server_id, short_name, name]));
        tools.push(json!({
            "name": name,
            "server_id": server_id,
            "short_name": short_name,
            "definition": definition,
            "description": description,
            "schema_hash": schema_hash,
            "catalog_version": version,
            "bundle": bundle,
            "requires": requires,
            "profiles": profiles,
            "intents": intents,
            "aliases": aliases,
            "risk": risk,
        }));
    }

    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut fallback: Vec<(u8, String)> = tools
        .iter()
        .map(|t| {
            (
                risk_fallback_priority(t["risk"].as_str().unwrap_or("")),
                t["name"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    fallback.sort();
    let fallback_names: Vec<String> = fallback.into_iter().map(|(_, n)| n).collect();

    let mut postings_map = Map::new();
    for (term, mut rows) in postings {
        rows.sort();
        postings_map.insert(
            term,
            Value::Array(rows.into_iter().map(|(n, f)| json!([n, f])).collect()),
        );
    }

    Ok(json!({
        "tools": tools,
        "by_server_short": by_server_short,
        "term_postings": postings_map,
        "fallback_names": fallback_names,
        "max_query_boost_chars": max_query_boost_chars,
    }))
}

pub fn op_apply_query_phrase_boosts(payload: &Value) -> RpcResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut scores: IndexMap<String, f64> = payload
        .get("score_by_name")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                .collect()
        })
        .unwrap_or_default();
    let qtext = payload.get("qtext").and_then(Value::as_str).unwrap_or("");
    let query_has_terms = payload
        .get("query_has_terms")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    apply_phrase_boosts(tools, &mut scores, qtext, query_has_terms);
    Ok(Value::Object(
        scores
            .into_iter()
            .map(|(name, score)| (name, json!(score)))
            .collect(),
    ))
}

/// Exact `_apply_query_phrase_boosts` scoring over an ordered score map.
fn apply_phrase_boosts(
    tools: &[Value],
    scores: &mut IndexMap<String, f64>,
    qtext: &str,
    query_has_terms: bool,
) {
    let use_sparse = query_has_terms && scores.len() * 8 < tools.len() * 7;
    let by_name: HashMap<&str, &Value> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(|n| (n, t)))
        .collect();
    let candidates: Vec<&Value> = if use_sparse {
        scores
            .keys()
            .filter_map(|n| by_name.get(n.as_str()).copied())
            .collect()
    } else {
        tools.iter().collect()
    };

    for tool in candidates {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        let short = tool.get("short_name").and_then(Value::as_str).unwrap_or("");
        let mut score = scores.get(name).copied().unwrap_or(0.0);
        if qtext == py_casefold(short) || qtext == py_casefold(name) {
            score += 1000.0;
        } else if tool
            .get("aliases")
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .any(|x| qtext == py_casefold(x))
            })
        {
            score += 500.0;
        } else if tool
            .get("intents")
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .any(|x| py_casefold(x).contains(qtext))
            })
        {
            score += 100.0;
        }
        if score > 0.0 {
            scores.insert(name.to_owned(), score);
        }
    }
}

/// `select_active_mcp_tools` ranking over an already-built catalog index.
///
/// Query profiling/term counts come from `mcp_query_profile`; process state,
/// wire freezing and catalog caching stay with the caller.
pub fn op_select_active_tool_names(payload: &Value) -> RpcResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let qtext = payload.get("qtext").and_then(Value::as_str).unwrap_or("");
    let max_boost = payload
        .get("max_query_boost_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let wanted = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_ACTIVE_LIMIT)
        .clamp(1, 8) as usize;
    let retained: Vec<String> = payload
        .get("retained_used")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let cap = payload
        .get("cap")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(wanted)
        .max(wanted);

    let mut scores: IndexMap<String, f64> = IndexMap::new();
    if let Some(terms) = payload.get("query_terms").and_then(Value::as_array) {
        for term_row in terms {
            let Some(row) = term_row.as_array() else {
                continue;
            };
            let Some(term) = row.first().and_then(Value::as_str) else {
                continue;
            };
            let frequency = row.get(1).and_then(Value::as_f64).unwrap_or(0.0);
            let Some(postings) = payload
                .get("term_postings")
                .and_then(Value::as_object)
                .and_then(|m| m.get(term))
                .and_then(Value::as_array)
                .filter(|rows| !rows.is_empty())
            else {
                continue;
            };
            let weight = 1.0 + tools.len() as f64 / postings.len() as f64;
            for posting in postings {
                let Some(pair) = posting.as_array() else {
                    continue;
                };
                let Some(name) = pair.first().and_then(Value::as_str) else {
                    continue;
                };
                let tool_frequency = pair.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                *scores.entry(name.to_owned()).or_insert(0.0) +=
                    frequency * tool_frequency * weight;
            }
        }
    }

    let query_has_terms = payload
        .get("query_terms")
        .and_then(Value::as_array)
        .is_some_and(|rows| !rows.is_empty());
    if !qtext.is_empty() && qtext.chars().count() <= max_boost {
        apply_phrase_boosts(tools, &mut scores, qtext, query_has_terms);
    }

    let mut ranked: Vec<(f64, String)> = scores
        .into_iter()
        .filter(|(_, score)| *score > 0.0)
        .map(|(name, score)| (-score, name))
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut selected: Vec<String> = Vec::new();
    for name in retained {
        if !selected.contains(&name) {
            selected.push(name);
        }
    }
    for (_, name) in ranked {
        if !selected.contains(&name) {
            selected.push(name);
        }
        if selected.len() >= wanted {
            break;
        }
    }
    if selected.is_empty() {
        selected = payload
            .get("fallback_names")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .take(wanted.min(4))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
    }
    selected.truncate(cap);
    let selected = expand_selected(tools, selected, Some(cap), true, true);
    Ok(json!(selected))
}

pub fn op_expand_bundles_and_deps(payload: &Value) -> RpcResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let selected_in: Vec<String> = payload
        .get("names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let bundle_limit = payload
        .get("bundle_limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let do_bundles = payload
        .get("expand_bundles")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let do_deps = payload
        .get("expand_deps")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    Ok(json!(expand_selected(
        tools,
        selected_in,
        bundle_limit,
        do_bundles,
        do_deps,
    )))
}

/// Bundle and dependency expansion shared by the standalone op and full selection.
fn expand_selected(
    tools: &[Value],
    selected_in: Vec<String>,
    bundle_limit: Option<usize>,
    do_bundles: bool,
    do_deps: bool,
) -> Vec<String> {
    let mut by_name: HashMap<String, &Value> = HashMap::new();
    let mut by_server_short: HashMap<(String, String), String> = HashMap::new();
    for t in tools {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        by_name.insert(name.to_owned(), t);
        let srv = t.get("server_id").and_then(Value::as_str).unwrap_or("");
        let short = t.get("short_name").and_then(Value::as_str).unwrap_or("");
        if !srv.is_empty() && !short.is_empty() {
            by_server_short.insert((srv.to_owned(), short.to_owned()), name.to_owned());
        }
    }

    let mut out: Vec<String> = Vec::new();
    for n in selected_in {
        if by_name.contains_key(&n) && !out.contains(&n) {
            out.push(n);
        }
    }

    if do_bundles {
        let limit = bundle_limit.unwrap_or(out.len());
        let mut bundles: Vec<String> = Vec::new();
        for name in &out {
            if let Some(b) = by_name[name]
                .get("bundle")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let bs = b.to_owned();
                if !bundles.contains(&bs) {
                    bundles.push(bs);
                }
            }
        }
        'outer: for b in bundles {
            for t in tools {
                if out.len() >= limit {
                    break 'outer;
                }
                if t.get("bundle").and_then(Value::as_str) == Some(b.as_str()) {
                    if let Some(tname) = t.get("name").and_then(Value::as_str) {
                        let ts = tname.to_owned();
                        if !out.contains(&ts) {
                            out.push(ts);
                        }
                    }
                }
            }
        }
    }

    if do_deps {
        let mut visiting: HashSet<String> = HashSet::new();
        #[allow(clippy::too_many_arguments)]
        fn visit(
            name: &str,
            depth: usize,
            by_name: &HashMap<String, &Value>,
            by_server_short: &HashMap<(String, String), String>,
            out: &mut Vec<String>,
            visiting: &mut HashSet<String>,
        ) {
            if depth > MAX_DEPENDENCY_DEPTH || visiting.contains(name) {
                return;
            }
            let Some(tool) = by_name.get(name) else {
                return;
            };
            visiting.insert(name.to_owned());
            let srv = tool.get("server_id").and_then(Value::as_str).unwrap_or("");
            if let Some(reqs) = tool.get("requires").and_then(Value::as_array) {
                for r in reqs {
                    let raw = str_or_empty(Some(r)).trim().to_owned();
                    if raw.is_empty() {
                        continue;
                    }
                    let dep = if by_name.contains_key(&raw) {
                        Some(raw)
                    } else {
                        by_server_short.get(&(srv.to_owned(), raw)).cloned()
                    };
                    let Some(dep) = dep else {
                        continue;
                    };
                    if visiting.contains(&dep) {
                        continue;
                    }
                    let owner_pos = out.iter().position(|x| x == name).unwrap_or(out.len());
                    if let Some(dep_pos) = out.iter().position(|x| x == &dep) {
                        if dep_pos > owner_pos {
                            out.remove(dep_pos);
                            out.insert(owner_pos, dep.clone());
                        }
                    } else {
                        out.insert(owner_pos, dep.clone());
                    }
                    visit(&dep, depth + 1, by_name, by_server_short, out, visiting);
                }
            }
            visiting.remove(name);
        }
        let snapshot_names = out.clone();
        for cur in snapshot_names {
            visit(&cur, 0, &by_name, &by_server_short, &mut out, &mut visiting);
        }
    }

    out
}

// ── Progressive Wrappers (lib/mcp/progressive.py) ───────────────────────────

fn progressive_query_terms(query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut terms = vec![q.clone()];
    let mut cur = String::new();
    for ch in q.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let t = std::mem::take(&mut cur);
            if !terms.contains(&t) {
                terms.push(t);
            }
        }
    }
    terms
}

pub fn compact_mcp_schema(schema: &Value, depth: usize) -> Value {
    let Some(map) = schema.as_object().filter(|_| depth <= 8) else {
        return if depth == 0 {
            json!({"type": "object", "properties": {}})
        } else {
            json!({})
        };
    };
    let mut out = Map::new();
    for (k, v) in map {
        if SEARCH_SCHEMA_KEYS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    let desc = str_or_empty(map.get("description"));
    if !desc.is_empty() {
        let mut t: String = desc.chars().take(SCHEMA_DESC_MAX).collect();
        if desc.chars().count() > SCHEMA_DESC_MAX {
            t.push('…');
        }
        out.insert("description".to_owned(), Value::String(t));
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut pout = Map::new();
        for (k, v) in props {
            if v.is_object() {
                pout.insert(k.clone(), compact_mcp_schema(v, depth + 1));
            }
        }
        out.insert("properties".to_owned(), Value::Object(pout));
    }
    if let Some(items) = map.get("items").filter(|i| i.is_object()) {
        out.insert("items".to_owned(), compact_mcp_schema(items, depth + 1));
    }
    for choice_key in ["oneOf", "anyOf", "allOf"] {
        if let Some(choices) = map.get(choice_key).and_then(Value::as_array) {
            let compacted: Vec<Value> = choices
                .iter()
                .take(16)
                .filter(|c| c.is_object())
                .map(|c| compact_mcp_schema(c, depth + 1))
                .collect();
            out.insert(choice_key.to_owned(), Value::Array(compacted));
        }
    }
    if depth == 0 {
        out.entry("type".to_owned()).or_insert(json!("object"));
        out.entry("properties".to_owned()).or_insert(json!({}));
    }
    Value::Object(out)
}

pub fn op_compact_schema(payload: &Value) -> RpcResult<Value> {
    let schema = payload.get("schema").unwrap_or(&Value::Null);
    let depth = payload.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(compact_mcp_schema(schema, depth))
}

pub fn op_progressive_search(payload: &Value) -> RpcResult<Value> {
    let defs = payload
        .get("defs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let safety = payload.get("safety").and_then(Value::as_object);
    let query = str_or_empty(payload.get("query"));
    let server = str_or_empty(payload.get("server"));
    let terms = progressive_query_terms(&query);
    if terms.is_empty() {
        let text = serde_json::to_string(&json!({
            "error": "query must not be empty",
            "matches": [],
        }))
        .unwrap_or_default()
        .replace(":", ": ")
        .replace(",", ", ");
        return Ok(json!({"text": text, "canonical": Value::Null}));
    }
    let server_filter = server.trim().to_lowercase();
    let result_limit = payload
        .get("limit")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .map(|n| n.clamp(1, MAX_SEARCH_RESULTS))
        .unwrap_or(5) as usize;
    let full_query = &terms[0];
    let mut ranked: Vec<(i64, String, Map<String, Value>, String)> = Vec::new();
    for def in defs {
        let fn_obj = def
            .get("function")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let name = str_or_empty(fn_obj.get("name"));
        let Some((server_name, short_name)) = parse_namespaced_name(&name) else {
            continue;
        };
        if !server_filter.is_empty() && server_name.to_lowercase() != server_filter {
            continue;
        }
        let desc = str_or_empty(fn_obj.get("description"));
        let name_text = format!("{name} {short_name}").to_lowercase();
        let desc_text = desc.to_lowercase();
        let mut score = 0i64;
        if full_query == &name.to_lowercase() || full_query == &short_name.to_lowercase() {
            score += 200;
        }
        if name_text.contains(full_query.as_str()) {
            score += 80;
        } else if desc_text.contains(full_query.as_str()) {
            score += 30;
        }
        for term in &terms[1..] {
            if name_text.contains(term.as_str()) {
                score += 20;
            } else if desc_text.contains(term.as_str()) {
                score += 6;
            }
        }
        if score > 0 {
            ranked.push((score, name, fn_obj, server_name));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let matches: Vec<Value> = ranked
        .iter()
        .take(result_limit)
        .map(|(_, name, fn_obj, server_name)| {
            let ro = py_truthy(safety.and_then(|s| s.get(name)));
            let params = fn_obj
                .get("parameters")
                .filter(|p| py_truthy(Some(p)))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            json!({
                "name": name,
                "server": server_name,
                "description": fn_obj.get("description").filter(|d| py_truthy(Some(d))).cloned().unwrap_or(json!("")),
                "input_schema": compact_mcp_schema(&params, 0),
                "read_only": ro,
                "invoke_with": if ro { MCP_READ_TOOL_NAME } else { MCP_WRITE_TOOL_NAME },
            })
        })
        .collect();
    let mut out = json!({
        "query": query,
        "server": if server.is_empty() { Value::Null } else { Value::String(server) },
        "matches": matches,
        "instruction": "Call invoke_with using {\"name\": match.name, \"arguments\": {...}}. Arguments must match input_schema exactly.",
    });
    let max_result_chars = payload
        .get("max_result_chars")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(SEARCH_MAX_RESULT_CHARS);
    let full_out = serde_json::to_string(&out).unwrap_or_default();
    let mut truncated = false;
    while out["matches"].as_array().is_some_and(|m| !m.is_empty())
        && serde_json::to_string(&out)
            .unwrap_or_default()
            .chars()
            .count()
            > max_result_chars
    {
        if let Some(arr) = out["matches"].as_array_mut() {
            arr.pop();
        }
        out["truncated_for_budget"] = Value::Bool(true);
        truncated = true;
    }
    if truncated {
        let instr = format!(
            "{} The page hit its bounded output budget; narrow the query for the omitted candidates.",
            out["instruction"].as_str().unwrap_or("")
        );
        out["instruction"] = Value::String(instr);
        return Ok(json!({
            "text": serde_json::to_string(&out).unwrap_or_default(),
            "canonical": full_out,
        }));
    }
    Ok(json!({
        "text": serde_json::to_string(&out).unwrap_or_default(),
        "canonical": Value::Null,
    }))
}

pub fn op_progressive_validate_call(payload: &Value) -> RpcResult<Value> {
    let wrapper = str_or_empty(payload.get("wrapper_name"));
    let name = str_or_empty(payload.get("namespaced_name"))
        .trim()
        .to_owned();
    let args_is_dict = payload
        .get("arguments_is_dict")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let info_present = payload
        .get("info_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let read_only = payload
        .get("read_only_hint")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if parse_namespaced_name(&name).is_none() {
        return Ok(json!({
            "refused": "MCP tool error: invalid namespaced name. Run search_mcp_tools and use the exact mcp__server__tool value it returns.",
        }));
    }
    if !args_is_dict {
        return Ok(json!({
            "refused": "MCP tool error: arguments must be a JSON object.",
        }));
    }
    if !info_present {
        return Ok(json!({
            "refused": "MCP tool error: tool is unavailable or unknown. Run search_mcp_tools again to refresh the enabled catalog.",
        }));
    }
    if wrapper == MCP_READ_TOOL_NAME && !read_only {
        return Ok(json!({
            "refused": format!(
                "MCP tool error: {name} is not annotated read-only; use {MCP_WRITE_TOOL_NAME} so serialization and approval apply."
            ),
        }));
    }
    if wrapper == MCP_WRITE_TOOL_NAME && read_only {
        return Ok(json!({
            "refused": format!(
                "MCP tool error: {name} is read-only; use {MCP_READ_TOOL_NAME} for the parallel safe path."
            ),
        }));
    }
    Ok(json!({"refused": Value::Null, "name": name}))
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn tool(
        name: &str,
        short: &str,
        bundle: &str,
        requires: &[&str],
        aliases: &[&str],
        intents: &[&str],
    ) -> Value {
        json!({
            "name": name,
            "server_id": "s",
            "short_name": short,
            "bundle": bundle,
            "requires": requires,
            "aliases": aliases,
            "intents": intents,
        })
    }

    #[test]
    fn select_ranks_posting_scores_and_respects_limit() {
        let tools = vec![
            tool("mcp__s__a", "a", "", &[], &[], &[]),
            tool("mcp__s__b", "b", "", &[], &[], &[]),
        ];
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {"alpha": [["mcp__s__a", 1]]},
            "query_terms": [["alpha", 1]],
            "qtext": "",
            "max_query_boost_chars": 32,
            "retained_used": [],
            "fallback_names": ["mcp__s__b", "mcp__s__a"],
            "limit": 1,
            "cap": 1,
        }))
        .unwrap();
        assert_eq!(out, json!(["mcp__s__a"]));
    }

    #[test]
    fn select_uses_precomputed_fallback_for_empty_query() {
        let tools: Vec<Value> = (0..6)
            .map(|i| {
                tool(
                    &format!("mcp__s__t{i}"),
                    &format!("t{i}"),
                    "",
                    &[],
                    &[],
                    &[],
                )
            })
            .collect();
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {},
            "query_terms": [],
            "qtext": "",
            "max_query_boost_chars": 32,
            "retained_used": [],
            "fallback_names": ["mcp__s__t5", "mcp__s__t1", "mcp__s__t3", "mcp__s__t0", "mcp__s__t4"],
            "limit": 4,
            "cap": 4,
        })).unwrap();
        assert_eq!(
            out,
            json!(["mcp__s__t5", "mcp__s__t1", "mcp__s__t3", "mcp__s__t0"])
        );
    }

    #[test]
    fn select_exact_short_name_boost_wins() {
        let tools = vec![
            tool("mcp__s__a", "a", "", &[], &[], &[]),
            tool("mcp__s__b", "target", "", &[], &[], &[]),
        ];
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {"target": [["mcp__s__a", 1], ["mcp__s__b", 1]]},
            "query_terms": [["target", 1]],
            "qtext": "target",
            "max_query_boost_chars": 32,
            "retained_used": [],
            "fallback_names": [],
            "limit": 1,
            "cap": 1,
        }))
        .unwrap();
        assert_eq!(out, json!(["mcp__s__b"]));
    }

    #[test]
    fn select_sparse_phrase_boost_skips_non_posting_tools() {
        let mut tools: Vec<Value> = (0..10)
            .map(|i| {
                tool(
                    &format!("mcp__s__t{i}"),
                    &format!("t{i}"),
                    "",
                    &[],
                    &[],
                    &[],
                )
            })
            .collect();
        tools.push(tool(
            "mcp__s__target",
            "unrelated",
            "",
            &[],
            &["target"],
            &[],
        ));
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {"alpha": [["mcp__s__t0", 1]]},
            "query_terms": [["alpha", 1]],
            "qtext": "target",
            "max_query_boost_chars": 32,
            "retained_used": [],
            "fallback_names": [],
            "limit": 1,
            "cap": 1,
        }))
        .unwrap();
        assert_eq!(out, json!(["mcp__s__t0"]));
    }

    #[test]
    fn select_expands_bundles_and_dependencies() {
        let tools = vec![
            tool("mcp__s__owner", "owner", "kit", &["dep"], &[], &[]),
            tool("mcp__s__dep", "dep", "", &[], &[], &[]),
            tool("mcp__s__mate", "mate", "kit", &[], &[], &[]),
        ];
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {"owner": [["mcp__s__owner", 1]]},
            "query_terms": [["owner", 1]],
            "qtext": "",
            "max_query_boost_chars": 32,
            "retained_used": [],
            "fallback_names": [],
            "limit": 1,
            "cap": 3,
        }))
        .unwrap();
        assert_eq!(out, json!(["mcp__s__dep", "mcp__s__owner", "mcp__s__mate"]));
    }

    #[test]
    fn select_overlong_query_still_uses_term_scores() {
        let tools = vec![tool("mcp__s__a", "a", "", &[], &[], &[])];
        let out = op_select_active_tool_names(&json!({
            "tools": tools,
            "term_postings": {"alpha": [["mcp__s__a", 1]]},
            "query_terms": [["alpha", 1]],
            "qtext": "z".repeat(40),
            "max_query_boost_chars": 8,
            "retained_used": [],
            "fallback_names": [],
            "limit": 1,
            "cap": 1,
        }))
        .unwrap();
        assert_eq!(out, json!(["mcp__s__a"]));
    }
}
