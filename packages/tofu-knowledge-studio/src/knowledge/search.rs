//! Hybrid lexical retrieval scoring, deduplication, and selection.
//!
//! Pure-Rust parity port of `packages/tofu-knowledge-studio/src`.

use crate::error::StudioResult;
use crate::knowledge::chunking::py_trim;
use crate::knowledge::tokenize::search_tokens;
use crate::util::{char_prefix, py_round};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub const CANDIDATE_LIMIT: usize = 80;
pub const RESULT_LIMIT: usize = 6;
pub const MAX_RESULT_CHARS: usize = 14_000;

const QUESTION_FILLERS: &[&str] = &[
    "能不能",
    "可不可以",
    "有没有",
    "是什么",
    "有哪些",
    "怎么样",
    "请问",
    "麻烦",
    "帮我",
    "告诉我",
    "我想知道",
    "关于",
    "一下",
    "什么",
    "哪些",
    "哪个",
    "怎么",
    "如何",
    "是否",
    "为何",
    "为什么",
    "需要",
    "应该",
    "可以",
    "能够",
];

const QUERY_EXPANSION_GROUPS: &[(&[&str], &[&str])] = &[
    (
        &["软件", "应用程序", "software", "application"],
        &["客户端", "应用", "app", "工具", "系统", "程序", "软件"],
    ),
    (
        &[
            "安装", "配置", "下载", "部署", "设置", "添加", "install", "setup",
        ],
        &["安装", "配置", "下载", "部署", "设置", "添加"],
    ),
];

fn md_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").expect("valid md link regex"))
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://\S+").expect("valid url regex"))
}

fn visual_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"visual evidence:.*?ocr text:").expect("valid visual regex"))
}

fn md_punct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[*_`#>|\-]+").expect("valid md punct regex"))
}

/// Python-like casefold for retrieval comparisons.
pub fn py_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == 'ß' || ch == 'ẞ' {
            out.push_str("ss");
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Normalize text by casefolding and stripping anything outside `[a-z0-9\u3400-\u9fff]`.
pub fn normalized(text: &str) -> String {
    let folded = py_casefold(text);
    folded
        .chars()
        .filter(|&c| matches!(c, 'a'..='z' | '0'..='9' | '\u{3400}'..='\u{9FFF}'))
        .collect()
}

fn focus_tokens(query: &str, fallback: &[String]) -> Vec<String> {
    let mut fillers: Vec<&str> = QUESTION_FILLERS.to_vec();
    fillers.sort_by_key(|a| std::cmp::Reverse(a.chars().count()));
    let mut focused = query.to_owned();
    for filler in fillers {
        focused = focused.replace(filler, " ");
    }
    let tokens = search_tokens(&focused, Some(32));
    if tokens.is_empty() {
        fallback.to_vec()
    } else {
        tokens
    }
}

fn expanded_tokens(compact: &str, original: &[String]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = original.iter().cloned().collect();

    for (triggers, related) in QUERY_EXPANSION_GROUPS {
        if !triggers.iter().any(|t| compact.contains(*t)) {
            continue;
        }
        for term in *related {
            for token in search_tokens(term, Some(16)) {
                if seen.insert(token.clone()) {
                    expanded.push(token);
                    if expanded.len() >= 32 {
                        return expanded;
                    }
                }
            }
        }
    }
    expanded
}

#[derive(Default)]
pub struct QueryTerms {
    pub tokens: Vec<String>,
    pub expanded: Vec<String>,
    pub candidates: Vec<String>,
}

/// Keep focus, expansion and original tokens in their first-seen order.
/// Callers supply their established case folding for matching expansion triggers.
pub fn query_terms(query: &str, compact: &str) -> QueryTerms {
    let original = search_tokens(query, Some(32));
    if original.is_empty() {
        return QueryTerms::default();
    }
    let tokens = focus_tokens(query, &original);
    let expanded = expanded_tokens(compact, &original);
    let mut seen = HashSet::new();
    let candidates = tokens
        .iter()
        .chain(&expanded)
        .chain(&original)
        .filter(|term| seen.insert(term.as_str()))
        .cloned()
        .collect();
    QueryTerms {
        tokens,
        expanded,
        candidates,
    }
}

/// RPC: knowledge_search_prepare_query
pub fn op_prepare_query(payload: &Value) -> StudioResult<Value> {
    let query = py_trim(payload.get("query").and_then(Value::as_str).unwrap_or(""));
    let terms = query_terms(query, &normalized(query));
    Ok(json!({
        "query": query,
        "tokens": terms.tokens,
        "expanded_tokens": terms.expanded,
        "candidate_tokens": terms.candidates,
        "candidate_limit": CANDIDATE_LIMIT,
    }))
}

fn evidence_text(text: &str) -> String {
    let value = py_casefold(text);
    let s1 = md_link_re().replace_all(&value, "$1");
    let s2 = url_re().replace_all(&s1, "");
    let s3 = visual_prefix_re().replacen(&s2, 1, "");
    let s4 = md_punct_re().replace_all(&s3, "");
    s4.chars()
        .filter(|&c| matches!(c, 'a'..='z' | '0'..='9' | '\u{3400}'..='\u{9FFF}'))
        .collect()
}

const SHINGLE_WIDTH: usize = 5;
type Shingle = [char; SHINGLE_WIDTH];

struct Evidence {
    text: String,
    len: usize,
    shingles: std::cell::OnceCell<HashSet<Shingle>>,
}

impl Evidence {
    fn new(text: String) -> Self {
        Self {
            len: text.chars().count(),
            text,
            shingles: Default::default(),
        }
    }

    fn shingles(&self) -> &HashSet<Shingle> {
        self.shingles.get_or_init(|| {
            let chars: Vec<_> = self.text.chars().take(6000).collect();
            chars
                .windows(SHINGLE_WIDTH)
                .map(|window| std::array::from_fn(|i| window[i]))
                .collect()
        })
    }

    fn near_duplicate(&self, other: &Self) -> bool {
        let (short, long) = if self.len <= other.len {
            (self, other)
        } else {
            (other, self)
        };
        if short.len == 0 {
            return false;
        }
        if short.text == long.text {
            return true;
        }
        if short.len < SHINGLE_WIDTH {
            return false;
        }
        if short.len >= 80 && long.text.contains(&short.text) {
            return true;
        }
        let a = short.shingles();
        let b = long.shingles();
        let overlap = a.intersection(b).count();
        let containment = overlap as f64 / a.len().min(b.len()) as f64;
        let jaccard = overlap as f64 / (a.len() + b.len() - overlap) as f64;
        containment >= 0.84 || jaccard >= 0.72
    }
}

/// Scope evidence to a single search. Compare full candidates with the actual
/// (possibly shortened) excerpts returned to the reader, preserving rank order.
pub struct RankedExcerpts {
    normalize: fn(&str) -> String,
    entries: Vec<(Map<String, Value>, Evidence)>,
}

impl RankedExcerpts {
    pub fn new(normalize: fn(&str) -> String) -> Self {
        Self {
            normalize,
            entries: Vec::new(),
        }
    }

    pub fn merge_duplicate(&mut self, text: &str, assets: &mut Vec<Value>) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let candidate = Evidence::new((self.normalize)(text));
        let Some((entry, _)) = self
            .entries
            .iter_mut()
            .find(|(_, existing)| candidate.near_duplicate(existing))
        else {
            return false;
        };
        if let Some(Value::Array(target)) = entry.get_mut("assets") {
            merge_assets(target, std::mem::take(assets));
        }
        true
    }

    pub fn push(&mut self, entry: Map<String, Value>) -> usize {
        let text = entry
            .get("excerpt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let evidence = Evidence::new((self.normalize)(text));
        self.entries.push((entry, evidence));
        self.entries.len()
    }

    pub fn into_values(self) -> Vec<Value> {
        self.entries
            .into_iter()
            .map(|(row, _)| Value::Object(row))
            .collect()
    }
}

fn merge_assets(target: &mut Vec<Value>, incoming: Vec<Value>) {
    let mut seen: HashSet<String> = target
        .iter()
        .filter_map(|a| a.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect();
    for asset in incoming {
        let asset_id = asset
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !asset_id.is_empty() && seen.insert(asset_id) {
            target.push(asset);
        }
    }
}

fn value_as_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn value_as_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn value_as_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn score_row(
    row: &Map<String, Value>,
    compact_query: &str,
    tokens_folded: &[String],
    expanded_folded: &[String],
) -> f64 {
    let raw_content = value_as_str(row.get("content"));
    let name = value_as_str(row.get("name"));
    let section = value_as_str(row.get("section"));

    let content = py_casefold(&raw_content);
    let metadata = py_casefold(&format!("{name} {section}"));
    let compact_content = normalized(&raw_content);

    let hits = tokens_folded
        .iter()
        .filter(|t| content.contains(t.as_str()))
        .count();
    let meta_hits = tokens_folded
        .iter()
        .filter(|t| metadata.contains(t.as_str()))
        .count();
    let semantic_hits = expanded_folded
        .iter()
        .filter(|t| content.contains(t.as_str()))
        .count();
    let semantic_meta_hits = expanded_folded
        .iter()
        .filter(|t| metadata.contains(t.as_str()))
        .count();

    let coverage = hits as f64 / tokens_folded.len().max(1) as f64;
    let semantic_coverage = semantic_hits as f64 / expanded_folded.len().max(1) as f64;
    let phrase = if compact_query.chars().count() >= 2 && compact_content.contains(compact_query) {
        1.0
    } else {
        0.0
    };
    let bm25 = (-value_as_f64(row.get("bm25_score"))).max(0.0);
    let vector_score = value_as_f64(row.get("vector_score")).clamp(0.0, 1.0);
    let rrf_score = value_as_f64(row.get("rrf_score")).max(0.0);

    let evidence_score = (bm25 * 1_000_000.0).ln_1p()
        + coverage * 4.0
        + phrase * 4.0
        + (meta_hits as f64) * 0.9
        + semantic_coverage * 1.8
        + (semantic_meta_hits as f64) * 0.25
        + vector_score * 5.0
        + (rrf_score * 60.0);

    let has_assets = row
        .get("assets")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let is_visual_proxy = has_assets && content.starts_with("visual evidence:");
    evidence_score * if is_visual_proxy { 0.8 } else { 1.0 }
}

fn neighbor_context(row: &Map<String, Value>) -> String {
    let content = value_as_str(row.get("content"));
    if content.chars().count() >= 900 {
        return content;
    }
    let next_content = match row.get("next_content") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return content,
    };
    // Python equality: row.get('next_section') == row.get('section')
    let next_sec = row.get("next_section").unwrap_or(&Value::Null);
    let cur_sec = row.get("section").unwrap_or(&Value::Null);
    if next_sec == cur_sec {
        let combined = format!("{content}\n\n{next_content}");
        char_prefix(&combined, 2400).to_owned()
    } else {
        content
    }
}

fn public_asset(asset: &Map<String, Value>, warnings: &mut Vec<String>) -> Value {
    let asset_id = value_as_str(asset.get("id"));
    let pages_raw = match asset.get("pages_json") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => "[]",
    };
    let pages = match serde_json::from_str::<Value>(pages_raw) {
        Ok(Value::Array(arr)) => Value::Array(arr),
        Ok(_) => Value::Array(Vec::new()),
        Err(err) => {
            warnings.push(format!(
                "invalid pages metadata for asset {asset_id}: {err}"
            ));
            Value::Array(Vec::new())
        }
    };
    let bbox_raw = match asset.get("bbox_json") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => "[]",
    };
    let bbox = match serde_json::from_str::<Value>(bbox_raw) {
        Ok(Value::Array(arr)) => Value::Array(arr),
        Ok(_) => Value::Array(Vec::new()),
        Err(err) => {
            warnings.push(format!(
                "invalid bounding-box metadata for asset {asset_id}: {err}"
            ));
            Value::Array(Vec::new())
        }
    };

    let str_or = |key: &str, default: &str| -> String {
        let s = value_as_str(asset.get(key));
        if s.is_empty() {
            default.to_owned()
        } else {
            s
        }
    };

    json!({
        "id": asset_id,
        "kind": str_or("kind", "image"),
        "mime_type": str_or("mime_type", "image/jpeg"),
        "width": value_as_i64(asset.get("width")),
        "height": value_as_i64(asset.get("height")),
        "page": value_as_i64(asset.get("page")),
        "pages": pages,
        "bbox": bbox,
        "caption": value_as_str(asset.get("caption")),
        "description": value_as_str(asset.get("description")),
        "enrichment_status": str_or("enrichment_status", "not_requested"),
        "url": format!("/api/v4/knowledge/assets/{asset_id}"),
        "thumbnail_url": format!("/api/v4/knowledge/assets/{asset_id}?thumbnail=1"),
    })
}

/// RPC: `knowledge_search_rank_and_select`
pub fn op_rank_and_select(payload: &Value) -> StudioResult<Value> {
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let tokens: Vec<String> = payload
        .get("tokens")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(py_casefold)
                .collect()
        })
        .unwrap_or_default();
    let expanded: Vec<String> = payload
        .get("expanded_tokens")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(py_casefold)
                .collect()
        })
        .unwrap_or_default();
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let limit_raw = value_as_i64(payload.get("limit"));
    let result_limit = (if limit_raw == 0 && payload.get("limit").is_none() {
        RESULT_LIMIT as i64
    } else {
        limit_raw
    })
    .clamp(1, 10) as usize;

    let compact_query = normalized(query);

    let mut scored: Vec<(f64, String, i64, &Map<String, Value>)> = Vec::with_capacity(rows.len());
    let mut doc_ids: HashSet<String> = HashSet::new();
    for row_val in rows {
        if let Value::Object(row) = row_val {
            let s = score_row(row, &compact_query, &tokens, &expanded);
            let name = value_as_str(row.get("name"));
            let ordinal = value_as_i64(row.get("ordinal"));
            let doc_id = value_as_str(row.get("document_id"));
            doc_ids.insert(doc_id);
            scored.push((s, name, ordinal, row));
        }
    }

    scored.sort_by(|a, b| {
        (-a.0)
            .total_cmp(&(-b.0))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let candidate_doc_count = doc_ids.len().max(1);
    let per_doc_limit = 2usize.max(result_limit.div_ceil(candidate_doc_count));

    let mut results = RankedExcerpts::new(evidence_text);
    let mut warnings: Vec<String> = Vec::new();
    let mut per_doc: HashMap<String, usize> = HashMap::new();
    let mut per_section: HashMap<(String, String), usize> = HashMap::new();
    let mut total_chars: usize = 0;

    for (score, name, ordinal, row) in scored {
        if score <= 0.0 {
            continue;
        }
        let doc_id = value_as_str(row.get("document_id"));
        if *per_doc.get(&doc_id).unwrap_or(&0) >= per_doc_limit {
            continue;
        }
        let section_raw = value_as_str(row.get("section"));
        let section_norm = normalized(&section_raw);
        let section_key = (doc_id.clone(), section_norm);
        if !section_key.1.is_empty() && *per_section.get(&section_key).unwrap_or(&0) >= 2 {
            continue;
        }
        let excerpt_full = neighbor_context(row);
        let excerpt_trimmed = py_trim(&excerpt_full);
        if excerpt_trimmed.is_empty() {
            continue;
        }
        let mut public_assets: Vec<Value> = row
            .get("assets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(|a| public_asset(a, &mut warnings))
                    .collect()
            })
            .unwrap_or_default();

        if results.merge_duplicate(excerpt_trimmed, &mut public_assets) {
            continue;
        }

        let remaining = MAX_RESULT_CHARS.saturating_sub(total_chars);
        if remaining < 300 {
            break;
        }
        let excerpt = char_prefix(excerpt_trimmed, 2600.min(remaining)).to_owned();
        let excerpt_chars = excerpt.chars().count();
        let location = value_as_str(row.get("location"));

        let mut entry = Map::with_capacity(7);
        entry.insert(
            "evidence_id".into(),
            Value::String(format!("{doc_id}:{ordinal}")),
        );
        entry.insert("source".into(), Value::String(name));
        entry.insert("section".into(), Value::String(section_raw));
        entry.insert("location".into(), Value::String(location));
        entry.insert("excerpt".into(), Value::String(excerpt));
        entry.insert("score".into(), json!(py_round(score, 4)));
        entry.insert("assets".into(), Value::Array(public_assets));
        let count = results.push(entry);

        total_chars += excerpt_chars;
        *per_doc.entry(doc_id).or_insert(0) += 1;
        *per_section.entry(section_key).or_insert(0) += 1;
        if count >= result_limit {
            break;
        }
    }

    Ok(json!({
        "results": results.into_values(),
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_matching_evidence_is_merged_and_first_occurrence_wins() {
        let rows: Vec<_> = ["a", "ab", "ab", "中文短句测试", "中文短句测试", "中文短句差异"]
            .iter().enumerate().map(|(i, text)| json!({
                "document_id":i.to_string(), "name":i.to_string(), "ordinal":0, "content":text, "bm25_score":-1
            })).collect();
        let out = op_rank_and_select(&json!({"query":"", "rows":rows})).unwrap();
        let mut ids: Vec<_> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["evidence_id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["0:0", "1:0", "3:0", "5:0"]);
    }

    #[test]
    fn query_terms_keep_identifier_parts_then_cjk_grams_without_duplicates() {
        let out = op_prepare_query(&json!({"query": "你好中 ToFu-db tofu DB"})).unwrap();
        let terms = json!(["tofu-db", "tofu", "db", "你好", "好中", "你好中"]);
        assert_eq!(out["tokens"], terms);
        assert_eq!(out["candidate_tokens"], terms);
    }

    #[test]
    fn test_prepare_query_expands_install_software_and_strips_fillers() {
        let out = op_prepare_query(&json!({"query": "员工需要安装什么软件"})).unwrap();
        let tokens: Vec<&str> = out["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let expanded: Vec<&str> = out["expanded_tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(!tokens.contains(&"需要"));
        assert!(!tokens.contains(&"什么"));
        assert!(tokens.contains(&"员工"));
        assert!(tokens.contains(&"安装"));
        assert!(expanded.contains(&"客户端"));
    }

    #[test]
    fn test_near_duplicate_suppresses_and_merges_assets() {
        let canonical = "NEBULA-7741 access procedure requires the employee to install the \
            company VPN client, sign in with SSO, and confirm the security certificate \
            before opening finance systems.";
        let copy = format!("{canonical}\nReference copy maintained by Workplace IT.");
        let prep = op_prepare_query(&json!({"query": "NEBULA-7741 VPN finance systems"})).unwrap();
        let rows = json!([
            {
                "document_id": "doc-a",
                "name": "handbook-a.txt",
                "ordinal": 0,
                "section": "",
                "location": "lines 1-1",
                "content": canonical,
                "bm25_score": -1.2,
                "assets": []
            },
            {
                "document_id": "doc-b",
                "name": "handbook-b.txt",
                "ordinal": 0,
                "section": "",
                "location": "lines 1-2",
                "content": copy,
                "bm25_score": -1.1,
                "assets": [{"id": "asset-1", "kind": "image", "mime_type": "image/png"}]
            }
        ]);
        let res = op_rank_and_select(&json!({
            "query": prep["query"],
            "tokens": prep["tokens"],
            "expanded_tokens": prep["expanded_tokens"],
            "rows": rows,
            "limit": 6,
        }))
        .unwrap();
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["assets"].as_array().unwrap().len(), 1);
        assert_eq!(
            results[0]["assets"][0]["url"],
            "/api/v4/knowledge/assets/asset-1"
        );
    }

    #[test]
    fn test_prepare_query_empty_punctuation_and_filler_fallback() {
        let empty = op_prepare_query(&json!({"query": "   \n\t  "})).unwrap();
        assert_eq!(empty["query"], "");
        assert_eq!(empty["tokens"], json!([]));
        assert_eq!(empty["candidate_limit"], CANDIDATE_LIMIT);

        let punct = op_prepare_query(&json!({"query": "!!! ??? ---"})).unwrap();
        assert_eq!(punct["tokens"], json!([]));
        assert_eq!(punct["candidate_tokens"], json!([]));

        // Filler-only query falls back to original tokens instead of returning empty
        let filler_only = op_prepare_query(&json!({"query": "是什么"})).unwrap();
        assert!(filler_only["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "是什么" || t == "什么"));

        // English software + setup triggers both expansion groups
        let en = op_prepare_query(&json!({"query": "install software"})).unwrap();
        let expanded: Vec<&str> = en["expanded_tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(expanded.contains(&"app"));
        assert!(expanded.contains(&"配置"));
    }

    #[test]
    fn test_rank_and_select_scoring_caps_neighbor_context_and_asset_warnings() {
        let rows = json!([
            {
                "document_id": "doc-1",
                "name": "guide.md",
                "ordinal": 0,
                "section": "Setup",
                "location": "line 1",
                "content": "Install VPN client immediately.",
                "next_section": "Setup",
                "next_content": "Then verify SSO token.",
                "bm25_score": -1.5,
                "assets": [{
                    "id": "img-1",
                    "pages_json": "{bad-json",
                    "bbox_json": "not-json"
                }]
            },
            {
                "document_id": "doc-1",
                "name": "guide.md",
                "ordinal": 1,
                "section": "Setup",
                "location": "line 20",
                "content": "VPN client certificate check for corporate laptops.",
                "next_section": "OtherSection",
                "next_content": "Should not merge across different sections.",
                "bm25_score": -1.0,
                "assets": []
            },
            {
                "document_id": "doc-1",
                "name": "guide.md",
                "ordinal": 2,
                "section": "Setup",
                "location": "line 40",
                "content": "Third chunk in same section must be capped at two per section.",
                "bm25_score": -0.9,
                "assets": []
            },
            {
                "document_id": "doc-2",
                "name": "visual.pdf",
                "ordinal": 0,
                "section": "Diagram",
                "location": "page 2",
                "content": "Visual evidence: Install VPN client diagram",
                "bm25_score": -1.5,
                "assets": [{"id": "img-2", "pages_json": "[2]", "bbox_json": "[0,0,10,10]"}]
            },
            {
                "document_id": "doc-3",
                "name": "irrelevant.txt",
                "ordinal": 0,
                "section": "Misc",
                "location": "line 1",
                "content": "Completely unrelated cafeteria menu.",
                "bm25_score": 0.0,
                "assets": []
            }
        ]);

        let out = op_rank_and_select(&json!({
            "query": "Install VPN client",
            "tokens": ["install", "vpn", "client"],
            "expanded_tokens": [],
            "rows": rows,
            "limit": 100, // clamped to 10
        }))
        .unwrap();

        let results = out["results"].as_array().unwrap();
        // doc-3 has score 0.0 (excluded), doc-1 ordinal 2 excluded by per-section cap of 2
        assert_eq!(results.len(), 3);
        // Non-visual text chunk outranks identical-BM25 visual proxy (0.8x multiplier)
        assert_eq!(results[0]["evidence_id"], "doc-1:0");
        assert!(results[0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("Then verify SSO token."));
        // Second chunk in Setup does NOT merge different next_section
        let second = results
            .iter()
            .find(|r| r["evidence_id"] == "doc-1:1")
            .expect("doc-1:1 kept");
        assert!(!second["excerpt"]
            .as_str()
            .unwrap()
            .contains("Should not merge"));
        // doc-2 visual proxy kept with valid parsed pages/bbox
        let visual = results
            .iter()
            .find(|r| r["evidence_id"] == "doc-2:0")
            .expect("doc-2:0 kept");
        assert_eq!(visual["assets"][0]["pages"], json!([2]));
        assert_eq!(visual["assets"][0]["bbox"], json!([0, 0, 10, 10]));
        assert!(results[0]["score"].as_f64().unwrap() > visual["score"].as_f64().unwrap());

        // Malformed pages_json & bbox_json produce two warnings
        let warnings = out["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0]
            .as_str()
            .unwrap()
            .contains("invalid pages metadata"));
        assert!(warnings[1]
            .as_str()
            .unwrap()
            .contains("invalid bounding-box metadata"));
    }
}
