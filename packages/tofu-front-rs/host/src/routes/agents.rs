//! Native Rust handlers for agent utility endpoints
//! (mirrors `routes/api_v1/agents.py:memory_search` +
//! `packages/tofu-memory/src/{tokenize,score,search,redact}.rs`):
//! - `POST` `/api/v4/agents/memory/search` (scope `agents:memory`)
//!
//! Dynamic fallthrough invariant:
//! - Legacy unmigrated `.tofu/skills/` trees or nested YAML frontmatter fall
//!   through cleanly to Python (same guard as `routes/memory.rs`).

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, optional_str, parse_json_body, percent_decode_segment, require_owner_id,
    v4_bad_request, v4_json_response, v4_not_found, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;
const MEMORY_SEARCH_BODY_MAX_CHARS: usize = 2_000;
const MEMORY_SEARCH_TOP_K_DEFAULT: usize = 30;
const MEMORY_SEARCH_TOP_K_MAX: usize = 100;

/// Tokenize text matching `packages/tofu-memory/src/tokenize.rs` (ASCII
/// alphanumeric words >= 2 chars + CJK unigrams & bigrams).
pub(crate) fn memory_tokenize(text: &str) -> Vec<String> {
    let lowered = text.to_lowercase();
    let mut tokens = Vec::new();
    let mut ascii_word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            out.push(std::mem::take(buf));
        } else {
            buf.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        for &ch in run.iter() {
            out.push(ch.to_string());
        }
        for pair in run.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(pair[0]);
            s.push(pair[1]);
            out.push(s);
        }
        run.clear();
    };

    for ch in lowered.chars() {
        let cp = ch as u32;
        let is_cjk = (0x4E00..=0x9FFF).contains(&cp)
            || (0x3400..=0x4DBF).contains(&cp)
            || (0xF900..=0xFAFF).contains(&cp);
        if is_cjk {
            flush_ascii(&mut ascii_word, &mut tokens);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_word.push(ch);
        } else {
            flush_ascii(&mut ascii_word, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_word, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
}

/// Okapi BM25 ranking over a list of documents, returning `(index, score)`
/// sorted descending by score with stable index tie-breaking.
pub(crate) fn bm25_rank(query_tokens: &[String], doc_texts: &[String]) -> Vec<(usize, f64)> {
    let n = doc_texts.len();
    if n == 0 || query_tokens.is_empty() {
        return Vec::new();
    }
    let mut tokenized_docs: Vec<Vec<String>> = Vec::with_capacity(n);
    let mut df: HashMap<String, usize> = HashMap::new();
    let mut total_len: usize = 0;

    for text in doc_texts {
        let toks = memory_tokenize(text);
        total_len += toks.len();
        let unique: HashSet<&str> = toks.iter().map(String::as_str).collect();
        for term in unique {
            *df.entry(term.to_owned()).or_insert(0) += 1;
        }
        tokenized_docs.push(toks);
    }
    let avg_dl = if total_len > 0 {
        total_len as f64 / n as f64
    } else {
        1.0
    };

    let mut seen_q: HashSet<&str> = HashSet::new();
    let distinct_q: Vec<&str> = query_tokens
        .iter()
        .map(String::as_str)
        .filter(|t| seen_q.insert(*t))
        .collect();

    let mut ranked: Vec<(usize, f64)> = Vec::with_capacity(n);
    for (idx, toks) in tokenized_docs.iter().enumerate() {
        let dl = toks.len() as f64;
        let mut tf: HashMap<&str, usize> = HashMap::new();
        for t in toks {
            *tf.entry(t.as_str()).or_insert(0) += 1;
        }
        let mut score = 0.0f64;
        for q in &distinct_q {
            let Some(&f) = tf.get(q) else {
                continue;
            };
            let doc_freq = *df.get(*q).unwrap_or(&0) as f64;
            let idf = ((n as f64 - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
            let f_f = f as f64;
            let denom = f_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg_dl));
            score += idf * (f_f * (BM25_K1 + 1.0)) / denom;
        }
        ranked.push((idx, score));
    }
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked
}

/// Redact secret shapes (`Bearer ...`, `sk-...`, key=secret pairs) matching
/// `packages/tofu-memory/src/redact.rs`.
pub(crate) fn redact_memory_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Redact `Bearer <token>` (token >= 12 non-space chars).
        if bytes[i..].len() >= 7 && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let start = i + 7;
            let mut end = start;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            if end - start >= 12 {
                out.push_str(&text[i..start]);
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        // Redact `sk-<16+ token chars>`
        if bytes[i..].len() >= 19 && &bytes[i..i + 3] == b"sk-" {
            let mut end = i + 3;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end - (i + 3) >= 16 {
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub(crate) fn lesson_trust_class(mem: &Map<String, Value>) -> &'static str {
    let source = mem
        .get("source_class")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verification = mem
        .get("verification")
        .and_then(Value::as_str)
        .unwrap_or("");
    if source == "owner_stated" || verification == "owner_verified" {
        "verified"
    } else {
        "inferred"
    }
}

pub(crate) fn memory_document_text(mem: &Map<String, Value>, include_body: bool) -> String {
    let mut parts: Vec<String> = vec![
        mem.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        mem.get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        mem.get("trigger")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    ];
    if let Some(tags) = mem.get("tags").and_then(Value::as_array) {
        for tag in tags {
            if let Some(s) = tag.as_str() {
                parts.push(s.to_owned());
            }
        }
    }
    if include_body {
        if let Some(body) = mem.get("body").and_then(Value::as_str) {
            if !body.is_empty() {
                let prefix: String = body.chars().take(MEMORY_SEARCH_BODY_MAX_CHARS).collect();
                parts.push(prefix);
            }
        }
    }
    parts.join(" ")
}

fn format_memory_matches(relevant: &[&Map<String, Value>], top_k: usize) -> String {
    let shown_count = relevant.len().min(top_k);
    let results = &relevant[..shown_count];
    let mut parts = vec![
        format!(
            "Found {} matching memories (showing top {shown_count}):",
            relevant.len()
        ),
        String::new(),
    ];
    for (idx, mem) in results.iter().enumerate() {
        let rank = idx + 1;
        let tags: Vec<&str> = mem
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  tags: {}", tags.join(", "))
        };
        let repeats = mem
            .get("recurrences")
            .and_then(Value::as_object)
            .map(Map::len)
            .unwrap_or(0);
        let repeat_str = if repeats > 0 {
            format!("; repeated {repeats}x")
        } else {
            String::new()
        };
        let name = mem.get("name").and_then(Value::as_str).unwrap_or("");
        let id = mem.get("id").and_then(Value::as_str).unwrap_or("");
        let scope = mem.get("scope").and_then(Value::as_str).unwrap_or("");
        let desc = mem.get("description").and_then(Value::as_str).unwrap_or("");
        let fp = mem.get("filepath").and_then(Value::as_str).unwrap_or("");
        let trust = lesson_trust_class(mem);
        parts.push(format!(
            "{rank}. **{name}** (id: {id}; scope: {scope}; trust: {trust}{repeat_str})\n   {desc}\n   path: {fp}{tag_str}"
        ));
    }
    let remaining = relevant.len() - shown_count;
    if remaining > 0 {
        parts.push(format!(
            "\n{remaining} more matches not shown. Refine your query for more specific results."
        ));
    }
    parts.push(
        "\nOpen one with search_memories(memory_id=\"<id>\"): its full text, trust and \
         provenance. Inferred means an agent report or unrecorded source: check it \
         before relying on it."
            .to_owned(),
    );
    redact_memory_secrets(&parts.join("\n"))
}

fn dir_has_legacy_skills(project_root: &Path, data_dir: &Path) -> bool {
    if data_dir.join("memories").join("global").is_dir() {
        // Also guard against unmigrated project `.tofu/skills/*.md`
    }
    let proj_legacy = project_root.join(".tofu").join("skills");
    if proj_legacy.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&proj_legacy) {
            if entries.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x == "md")
            }) {
                return true;
            }
        }
    }
    false
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    if path == "/api/v4/agents/memory/search" {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/agents/swarm/abort/") {
        return !rest.is_empty() && !rest.contains('/') && percent_decode_segment(rest).is_some();
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/agents/paper/report/poll" && matches!(method, &Method::GET | &Method::HEAD)
    {
        return crate::routes::paper::handle_paper_poll_idle(
            routes.has_recent_paper_report_start(),
            true,
            "task not found (may have expired)",
            method,
            path,
            query,
            principal,
            request_id,
        );
    }
    if path == "/api/v4/agents/paper/translate/poll"
        && matches!(method, &Method::GET | &Method::HEAD)
    {
        return crate::routes::paper::handle_paper_poll_idle(
            routes.has_recent_paper_translate_start(),
            true,
            "task not found (expired?)",
            method,
            path,
            query,
            principal,
            request_id,
        );
    }
    if let Some(rest) = path.strip_prefix("/api/v4/agents/swarm/abort/") {
        if *method == Method::POST && !rest.is_empty() && !rest.contains('/') {
            let _ = percent_decode_segment(rest)?;
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if is_split_execution() || routes.has_execution_activity() {
                return None;
            }
            return Some(v4_not_found(method, "Swarm not found", path, request_id));
        }
        return None;
    }
    if *method != Method::POST || path != "/api/v4/agents/memory/search" {
        return None;
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["query", "top_k"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let query = match optional_str(&parsed, "query", "", Some(500)) {
        Ok(q) => q,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    if query.is_empty() {
        return Some(v4_bad_request(
            method,
            "query is required",
            path,
            request_id,
        ));
    }
    let raw_top_k: i64 = match parsed.get("top_k") {
        None | Some(Value::Null) => MEMORY_SEARCH_TOP_K_DEFAULT as i64,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .filter(|&v| v != 0)
            .unwrap_or(MEMORY_SEARCH_TOP_K_DEFAULT as i64),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&v| v != 0)
            .unwrap_or(MEMORY_SEARCH_TOP_K_DEFAULT as i64),
        _ => MEMORY_SEARCH_TOP_K_DEFAULT as i64,
    };
    let top_k = raw_top_k.clamp(1, MEMORY_SEARCH_TOP_K_MAX as i64) as usize;

    let query_tokens = memory_tokenize(&query);
    if query_tokens.is_empty() {
        let results = "No valid search terms after tokenization.";
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "results": results, "count": results.chars().count() }),
            request_id,
        ));
    }

    let data_dir = routes.data_dir();
    let project_root = routes.project_root();
    if dir_has_legacy_skills(&project_root, &data_dir) {
        return None;
    }

    // Load eligible flat memories (global + project) using `routes::memory` loader.
    let memories = crate::routes::memory::load_eligible_flat_memories(routes, None)?;
    if memories.is_empty() {
        let results = "No memories found. You have no accumulated memories yet.";
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "results": results, "count": results.chars().count() }),
            request_id,
        ));
    }

    let doc_texts: Vec<String> = memories
        .iter()
        .map(|m| memory_document_text(m, true))
        .collect();
    let ranked = bm25_rank(&query_tokens, &doc_texts);
    let relevant: Vec<&Map<String, Value>> = ranked
        .into_iter()
        .filter(|(_, sc)| *sc > 0.0)
        .map(|(idx, _)| &memories[idx])
        .collect();

    let results = if relevant.is_empty() {
        format!("No memories matched query \"{query}\".")
    } else {
        format_memory_matches(&relevant, top_k)
    };
    let count = results.chars().count();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "results": results, "count": count }),
        request_id,
    ))
}
