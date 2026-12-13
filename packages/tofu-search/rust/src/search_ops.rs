//! Deep search orchestration, engine response classification, candidate
//! accumulation, ranking, vertical planning/formatting, MCP metadata, and
//! config parsing operations backing the thin Python runtime layer.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::authority;
use crate::engine_ops;
use crate::fusion::{self, SearchCandidate};
use crate::html::tokenizer;
use crate::html::tree::ROOT;
use crate::json_lite::JsonValue;
use crate::providers_api;
use crate::pyurl;
use crate::quality::{self, RowFields};
use crate::query_plan::{self, SiteScope, MAX_QUERY_CHARS};
use crate::rerank;
use crate::safety;
use crate::structured;
use crate::urlkey;
use crate::vertical_parsers;

const SOFT_BLOCK_BODY_BYTES: usize = 20_000;
const MIN_PROVIDER_CONTENT_CHARS: usize = 200;
const RRF_RANK_OFFSET: f64 = 60.0;

const XHS_CARD_EXTRACT_JS: &str = r#"
(() => {
  const out = [];
  const seen = new Set();
  const anchors = Array.from(document.querySelectorAll(
    'a[href*="/explore/"], a[href*="/search_result/"]'));
  for (const a of anchors) {
    let href = a.href || '';
    if (!href) continue;
    try { href = new URL(href, location.origin).href; } catch (e) { continue; }
    if (!/\/(explore|search_result)\//.test(href)) continue;
    const key = href.split('?')[0];
    if (seen.has(key)) continue;
    let card = a.closest('section.note-item, div.note-item, section, div');
    let title = '';
    const titleNode = (card && (card.querySelector('.title, .note-title, span.title')))
      || a.querySelector('.title, span');
    if (titleNode) title = (titleNode.innerText || titleNode.textContent || '').trim();
    if (!title && card) {
      const txt = (card.innerText || '').trim().split('\n').map(s => s.trim()).filter(Boolean);
      if (txt.length) title = txt[0];
    }
    if (!title) title = (a.innerText || a.textContent || '').trim();
    if (!title) continue;
    let snippet = '';
    if (card) {
      const author = card.querySelector('.author, .name, .user-name');
      const count = card.querySelector('.count, .like-wrapper, .like');
      const parts = [];
      if (author) parts.push((author.innerText || '').trim());
      if (count) parts.push((count.innerText || '').trim());
      snippet = parts.filter(Boolean).join(' · ');
    }
    seen.add(key);
    out.push({ title: title.slice(0, 200), snippet: snippet.slice(0, 300), url: href });
    if (out.length >= 30) break;
  }
  return out;
})()
"#;

const MCP_SERVER_INSTRUCTIONS: &str = "\
Web research tools: multi-engine search with page content already fetched,
single-page reading, authoritative lookups for structured identifiers, and a
citation checker.

Prefer `web_search` as the entry point -- it already fetches and cleans page
content, and already enriches results when the query contains a structured
identifier. Reach for `fetch_page` to read one specific URL in depth, and for
`search_vertical` only when you want specialist data WITHOUT web results.
";

const MCP_WEB_SEARCH_DESC: &str = "\
Search the web across multiple engines (DuckDuckGo, Brave, Bing, \
SearXNG when configured, Marginalia, plus keyed gateway sources \
when configured) in parallel. Return provider \
snippets and available fetched page content with evidence labels; \
read those labels to distinguish listings from page evidence.\n\n\
A query containing a structured identifier (CVE ID, arXiv ID, \
DOI, stock ticker, PyPI/npm package, GitHub repo, IP address) is \
automatically enriched with data from the matching authoritative \
API, so there is no need to call `search_vertical` as well.\n\n\
Recommended strategy: search once with a well-formed query, read \
the returned content, then use `fetch_page` on any URL that needs \
more depth. One call can take up to ~45 seconds; prefer a single \
specific query over several vague ones. Results are returned as \
formatted text with titles, URLs, provider listings, URL hints \
(not proof of authority), and query-focused excerpts. Similar \
search candidates preserve additional discovered URLs for \
`fetch_page`; they are not verified duplicates or independent \
corroboration. Their shared count is at most `max_results`. \
The default shared excerpt budget is 18,000 Unicode characters \
across all sources (the exact token count depends on language and \
the host model); increase `content_budget_chars` only when the \
question genuinely needs more source detail. \
`max_results` is clamped to 1..12.";

const MCP_FETCH_PAGE_DESC: &str = "\
Fetch and read one web page (HTML, PDF or plain text), returning \
cleaned article text rather than raw markup.\n\n\
A recognized HTML #fragment focuses on its section or definition. \
Unresolved anchors and plain-text readers may return the whole \
page; omit the fragment to request the whole document.\n\n\
Set `query` to a question when you need focused evidence from a \
long page. This selects original passages within `max_chars`, \
without summarizing or making a model call. Marked gaps and \
unselected text do not establish absence; omit `query` for \
ordinary page reading.\n\n\
Use it when the user gives you a URL, or to read in depth a page \
`web_search` surfaced. Browser rendering is optional: it requires \
an available browser integration or installed Playwright browser. \
Access challenges may still prevent reading. Text PDF extraction \
is included locally; enhanced layout is optional. Scanned PDFs \
without a text layer require OCR and may be unavailable.\n\n\
Returns the extracted text, truncated at `max_chars`. Returns an \
explicit failure note, including the cause when known, when the page cannot be \
read — treat that as \"this page is unavailable\", not as \"this \
page is empty\".";

const MCP_VERIFY_CITATIONS_DESC: &str = "\
Check a bibliography for hallucinated or non-existent references \
against authoritative catalogues (CrossRef, arXiv, Semantic \
Scholar). No LLM calls — every verdict is backed by a lookup.\n\n\
Accepts BibTeX, a plain reference list, or prose containing \
citations; set `format` to force one, otherwise it is detected.\n\n\
Each entry gets one of THREE verdicts, and the distinction matters:\n\
- `verified`: an authoritative record matches the claim.\n\
- `suspicious`: a concrete DOI/arXiv ID that definitively does NOT \
resolve, or resolves to a different paper. This is real evidence \
of fabrication.\n\
- `unverifiable`: could neither confirm nor refute — no usable \
identifier, a catalogue coverage gap, a book/dataset, or a \
rate-limit. NEVER report these to the user as fake; the honest \
phrasing is \"I could not check this one\".\n\n\
Every verdict carries an `evidence` object with the exact \
catalogue URL checked, the matched title and a similarity score. \
Quote that evidence when explaining a verdict instead of asserting \
it bare.";

const MCP_HEALTH_DESC: &str = "\
Operational state of the search stack: per-domain circuit \
breakers, fetch cache hit rates and the current concurrency \
limit. Read this to explain WHY searches are failing (an engine \
tripped its breaker) rather than to answer a user question.";

fn j_str(s: impl Into<String>) -> JsonValue {
    JsonValue::Str(s.into())
}

fn j_bool(b: bool) -> JsonValue {
    JsonValue::Bool(b)
}

fn j_int(n: i64) -> JsonValue {
    JsonValue::Int(n)
}

fn j_usize(n: usize) -> JsonValue {
    JsonValue::Int(n as i64)
}

fn j_f64(v: f64) -> JsonValue {
    JsonValue::Float(v)
}

fn j_str_vec(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().cloned().map(JsonValue::Str).collect())
}

fn json_str_list(val: Option<&JsonValue>) -> Vec<String> {
    val.and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn take_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn format_commas_i64(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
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
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ── IDNA normalization helper for authority & rerank CLI ops ─────────────────

pub fn idna_ascii_url(url: &str) -> Option<String> {
    let split = pyurl::urlsplit(url, "").ok()?;
    let host = pyurl::hostname(&split.netloc)?;
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let ascii = idna::domain_to_ascii(trimmed).ok()?.to_ascii_lowercase();
    let port = pyurl::port(&split.netloc).ok().flatten();
    let netloc = match port {
        Some(p) => format!("{ascii}:{p}"),
        None => ascii,
    };
    let mut out = String::new();
    if !split.scheme.is_empty() {
        out.push_str(&split.scheme);
        out.push_str("://");
    }
    out.push_str(&netloc);
    out.push_str(&split.path);
    if !split.query.is_empty() {
        out.push('?');
        out.push_str(&split.query);
    }
    if !split.fragment.is_empty() {
        out.push('#');
        out.push_str(&split.fragment);
    }
    Some(out)
}

pub fn host_brand_labels_with_idna(url: &str) -> Vec<String> {
    if let Some(set) = authority::host_brand_labels(url) {
        return set.into_iter().collect();
    }
    if let Some(ascii_url) = idna_ascii_url(url) {
        if let Some(set) = authority::host_brand_labels(&ascii_url) {
            return set.into_iter().collect();
        }
    }
    Vec::new()
}

pub fn classify_authority_with_idna(url: &str, query: &str) -> &'static str {
    if let Some(hint) = authority::classify_authority(url, query) {
        return hint;
    }
    if let Some(ascii_url) = idna_ascii_url(url) {
        if let Some(hint) = authority::classify_authority(&ascii_url, query) {
            return hint;
        }
    }
    "neutral"
}

pub fn diversify_by_entity_with_idna(
    query: &str,
    scores: &[f64],
    urls: &[String],
    top_k: i64,
) -> Option<Vec<usize>> {
    match rerank::diversify_by_entity(query, scores, urls, top_k) {
        rerank::EntityOutcome::Ranks(ranks) => Some(ranks),
        rerank::EntityOutcome::NoDiversify => None,
        rerank::EntityOutcome::Deferred => {
            let normalized: Vec<String> = urls
                .iter()
                .map(|u| idna_ascii_url(u).unwrap_or_else(|| u.clone()))
                .collect();
            match rerank::diversify_by_entity(query, scores, &normalized, top_k) {
                rerank::EntityOutcome::Ranks(ranks) => Some(ranks),
                rerank::EntityOutcome::NoDiversify | rerank::EntityOutcome::Deferred => None,
            }
        }
    }
}

// ── Orchestrator helpers ─────────────────────────────────────────────────────

pub fn validate_search_request(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let raw_freshness = payload.get_str("freshness").unwrap_or("");
    let query_chars = query.trim().chars().count();
    let unknown_freshness =
        !raw_freshness.is_empty() && !matches!(raw_freshness, "day" | "week" | "month" | "year");
    let freshness = if unknown_freshness { "" } else { raw_freshness };
    if query_chars > MAX_QUERY_CHARS {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("reason".into(), j_str("query_too_long")),
            (
                "detail".into(),
                j_str(format!(
                    "The query is {query_chars} characters; search engines accept at most \
                     {MAX_QUERY_CHARS}, so no engine was queried."
                )),
            ),
            ("query_chars".into(), j_usize(query_chars)),
            ("freshness".into(), j_str(freshness)),
            ("unknown_freshness".into(), j_bool(unknown_freshness)),
        ]);
    }
    JsonValue::Object(vec![
        ("ok".into(), j_bool(true)),
        ("query_chars".into(), j_usize(query_chars)),
        ("freshness".into(), j_str(freshness)),
        ("unknown_freshness".into(), j_bool(unknown_freshness)),
    ])
}

pub fn evaluate_engine_batch(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let skip_domains = json_str_list(payload.get("skip_domains"));
    let rows = payload.get_array("rows").unwrap_or(&[]);
    let mut blocked = 0usize;
    let mut allowed_fields: Vec<(&str, &str, &str, &str, &str)> = Vec::new();
    for row in rows {
        if row.as_object().is_some() {
            let url = row.get_str("url").unwrap_or("");
            if safety::url_is_blocked(url, &skip_domains) {
                blocked += 1;
                continue;
            }
            allowed_fields.push((
                row.get_str("title").unwrap_or(""),
                row.get_str("snippet").unwrap_or(""),
                url,
                row.get_str("full_content").unwrap_or(""),
                row.get_str("source").unwrap_or(""),
            ));
        }
    }
    let rf: Vec<RowFields<'_>> = allowed_fields
        .iter()
        .map(|&(t, s, u, f, src)| RowFields {
            title: t,
            snippet: s,
            url: u,
            full_content: f,
            source: src,
        })
        .collect();
    let unrelated = if rf.is_empty() {
        JsonValue::Null
    } else {
        match quality::unrelated_serp_evidence(query, &rf) {
            None => JsonValue::Null,
            Some(ev) => JsonValue::Object(vec![
                ("identifiers".into(), j_str_vec(&ev.identifiers)),
                ("result_count".into(), j_usize(ev.result_count)),
                ("titles".into(), j_str_vec(&ev.titles)),
            ]),
        }
    };
    JsonValue::Object(vec![
        ("blocked".into(), j_usize(blocked)),
        ("unrelated".into(), unrelated),
    ])
}

pub fn filter_fetchable_batch(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let rows = payload.get_array("rows").unwrap_or(&[]);
    let gate_enabled = payload.get_bool("gate_enabled").unwrap_or(true);
    let min_query_terms = payload.get_i64("min_query_terms").unwrap_or(2).max(0) as usize;
    let min_fetch = payload.get_i64("min_fetch").unwrap_or(3).max(0) as usize;

    let mut non_full_indices: Vec<usize> = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let fc = row.get_str("full_content").unwrap_or("");
        if fc.is_empty() {
            non_full_indices.push(idx);
        }
    }
    if non_full_indices.is_empty() {
        return JsonValue::Array(Vec::new());
    }
    if !gate_enabled {
        return JsonValue::Array(non_full_indices.into_iter().map(j_usize).collect());
    }

    let sub_pairs: Vec<(String, String)> = non_full_indices
        .iter()
        .map(|&i| {
            let r = &rows[i];
            (
                r.get_str("title").unwrap_or("").to_string(),
                r.get_str("snippet").unwrap_or("").to_string(),
            )
        })
        .collect();
    let (to_fetch_sub, _skipped) =
        quality::partition_fetchable(query, &sub_pairs, min_query_terms, min_fetch);

    let floor_keys: HashSet<String> = non_full_indices
        .iter()
        .take(min_fetch)
        .map(|&i| urlkey::canonical_url_key(rows[i].get_str("url").unwrap_or("")))
        .collect();

    let mut selected: Vec<usize> = to_fetch_sub
        .into_iter()
        .map(|sub_i| non_full_indices[sub_i])
        .filter(|&orig_i| {
            let rel = rows[orig_i].get_str("relevance").unwrap_or("");
            if rel != "weak_match" {
                return true;
            }
            let key = urlkey::canonical_url_key(rows[orig_i].get_str("url").unwrap_or(""));
            floor_keys.contains(&key)
        })
        .collect();

    selected
        .sort_by_key(|&orig_i| rows[orig_i].get_str("relevance").unwrap_or("") != "lexical_match");
    JsonValue::Array(selected.into_iter().map(j_usize).collect())
}

pub fn format_pipeline_summary(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let st = payload.get("step_timings");
    let step_val = |k: &str| st.and_then(|o| o.get_f64(k)).unwrap_or(0.0);
    let step_names = [
        "step1_engines",
        "step2_url_dedup",
        "step3_content_dedup",
        "step4_page_fetch",
        "step5_llm_filter",
        "step6_bm25_rerank",
    ];
    let timing_str = step_names
        .iter()
        .map(|&k| format!("{k}={:.1}s", step_val(k)))
        .collect::<Vec<_>>()
        .join(", ");

    let raw_count = payload.get_i64("raw_count").unwrap_or(0);
    let url_dedup_count = payload.get_i64("url_dedup_count").unwrap_or(0);
    let content_dedup_count = payload.get_i64("content_dedup_count").unwrap_or(0);
    let fetched_raw_count = payload.get_i64("fetched_raw_count").unwrap_or(0);
    let full_content_dedup_count = payload.get_i64("full_content_dedup_count").unwrap_or(0);
    let irrelevant_count = payload.get_i64("irrelevant_count").unwrap_or(0);
    let relevant_count = payload.get_i64("relevant_count").unwrap_or(0);
    let final_count = payload.get_i64("final_count").unwrap_or(0);
    let pipeline_total = payload.get_f64("pipeline_total").unwrap_or(0.0);
    let q60 = py_repr_str(take_chars(query, 60));

    let summary_line = format!(
        "[Search] Pipeline: {raw_count} raw -> {url_dedup_count} url-dedup -> \
         {content_dedup_count} content-dedup -> {fetched_raw_count} fetched -> \
         -{full_content_dedup_count} mirrored -> -{irrelevant_count} irrelevant -> \
         {relevant_count} relevant -> {final_count} reranked  \
         TOTAL={pipeline_total:.1}s  [{timing_str}]  query={q60}"
    );

    let url_timings = payload.get_array("url_timings").unwrap_or(&[]);
    let mut rows: Vec<(&str, f64, bool)> = url_timings
        .iter()
        .filter_map(|r| {
            let a = r.as_array()?;
            Some((
                a.first()?.as_str()?,
                a.get(1)?.as_f64()?,
                a.get(2)?.as_bool()?,
            ))
        })
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    let slow_line = if rows.is_empty() {
        String::new()
    } else {
        let s = rows
            .into_iter()
            .take(8)
            .map(|(u, et, ok)| {
                format!(
                    "[{}]{}={et:.1}s",
                    if ok { "ok" } else { "fail" },
                    take_chars(u, 50)
                )
            })
            .collect::<Vec<_>>()
            .join("  ");
        format!("[Fetch] Timing breakdown (slowest first): {s}")
    };

    let mut warnings = Vec::new();
    let s4 = step_val("step4_page_fetch");
    if s4 > 15.0 {
        warnings.push(j_str(format!(
            "[Search] SLOW step4_page_fetch={s4:.1}s (>15s threshold). query={q60}"
        )));
    }
    let s5 = step_val("step5_llm_filter");
    if s5 > 20.0 {
        warnings.push(j_str(format!(
            "[Search] SLOW step5_llm_filter={s5:.1}s (>20s threshold). query={q60}"
        )));
    }
    if pipeline_total > 30.0 {
        warnings.push(j_str(format!(
            "[Search] SLOW PIPELINE total={pipeline_total:.1}s (>30s threshold) — \
             breakdown: {timing_str}  query={q60}"
        )));
    }

    JsonValue::Object(vec![
        ("summary".into(), j_str(summary_line)),
        ("slow_line".into(), j_str(slow_line)),
        ("warnings".into(), JsonValue::Array(warnings)),
    ])
}

// ── Deepen candidate selection ───────────────────────────────────────────────

pub fn select_deepen_candidates(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let results = payload.get_array("results").unwrap_or(&[]);
    let skip_domains = json_str_list(payload.get("skip_domains"));
    let extra_skip = json_str_list(payload.get("fetch_skip_domains"));
    let max_links = payload.get_i64("max_links").unwrap_or(4).max(0) as usize;

    let scopes = query_plan::site_scopes(query);
    let subject_terms: HashSet<String> = query_plan::plan_query(query, "")
        .subject_terms
        .into_iter()
        .collect();
    let visited: HashSet<String> = results
        .iter()
        .filter_map(|r| r.get_str("url").filter(|u| !u.is_empty()))
        .map(urlkey::canonical_url_key)
        .collect();

    let rows: Vec<(&str, &str, &str)> = results
        .iter()
        .map(|r| {
            (
                r.get_str("url").unwrap_or(""),
                r.get_str("relevance").unwrap_or(""),
                r.get_str("full_content").unwrap_or(""),
            )
        })
        .collect();

    let harvested = quality::harvest_links(&rows);
    let mut seen_cand: HashSet<String> = HashSet::new();
    let mut scored: Vec<(f64, usize, String, String, String)> = Vec::new();
    for (idx, h) in harvested.into_iter().enumerate() {
        let (anchor, url, parent) = (h.anchor, h.url, h.parent);
        if !query_plan::matches_site_constraints(&url, &scopes) {
            continue;
        }
        let key = urlkey::canonical_url_key(&url);
        if visited.contains(&key) || seen_cand.contains(&key) {
            continue;
        }
        let dom = pyurl::urlsplit(&url, "")
            .map(|s| s.netloc.to_lowercase())
            .unwrap_or_default();
        if dom.is_empty()
            || safety::url_is_blocked(&url, &skip_domains)
            || safety::fetch_skip_entry(&url, &extra_skip).is_some()
        {
            continue;
        }
        seen_cand.insert(key);
        let score = quality::score_deepen_candidate(&subject_terms, &anchor, &url);
        if score <= 0.0 {
            continue;
        }
        scored.push((score, idx, url, anchor, parent));
    }

    let total_scored = scored.len();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let chosen: Vec<JsonValue> = scored
        .into_iter()
        .take(max_links)
        .map(|(_s, _i, url, anchor, parent)| {
            JsonValue::Object(vec![
                ("url".into(), j_str(url)),
                ("anchor".into(), j_str(anchor)),
                ("parent".into(), j_str(parent)),
            ])
        })
        .collect();

    JsonValue::Object(vec![
        ("chosen".into(), JsonValue::Array(chosen)),
        ("total_scored".into(), j_usize(total_scored)),
    ])
}

// ── Search HTTP response & browser fallback classifiers ──────────────────────

fn has_challenge_form(body: &str) -> bool {
    if !body.contains("challenge-form") {
        return false;
    }
    let dom = tokenizer::parse(body);
    dom.descendants(ROOT).into_iter().any(|id| {
        dom.name(id) == Some("form")
            && dom
                .attr_str(id, "id")
                .is_some_and(|v| v == "challenge-form")
    })
}

pub fn classify_search_response(payload: &JsonValue) -> JsonValue {
    let status = payload.get_i64("status_code").unwrap_or(0);
    let cf_mitigated = payload.get_str("cf_mitigated").unwrap_or("").to_lowercase();
    let parsed_count = payload.get_i64("parsed_count").unwrap_or(0);
    let body = payload.get_str("body").unwrap_or("");
    let body_len = body.chars().count();

    if status != 200 {
        return JsonValue::Object(vec![
            ("kind".into(), j_str("status")),
            ("value".into(), j_int(status)),
        ]);
    }
    if cf_mitigated == "challenge" {
        return JsonValue::Object(vec![
            ("kind".into(), j_str("soft")),
            ("value".into(), j_usize(body_len)),
        ]);
    }
    if parsed_count > 0 {
        return JsonValue::Object(vec![
            ("kind".into(), j_str("results")),
            ("value".into(), j_int(parsed_count)),
        ]);
    }
    if body_len > SOFT_BLOCK_BODY_BYTES || has_challenge_form(body) {
        return JsonValue::Object(vec![
            ("kind".into(), j_str("soft")),
            ("value".into(), j_usize(body_len)),
        ]);
    }
    JsonValue::Object(vec![
        ("kind".into(), j_str("empty")),
        ("value".into(), JsonValue::Null),
    ])
}

pub fn classify_browser_serp_outcome(payload: &JsonValue) -> JsonValue {
    let structured = payload.get_bool("structured").unwrap_or(false);
    let kind = payload.get_str("kind").unwrap_or("");
    let reason = payload.get_str("reason").unwrap_or("");
    let status = payload.get_i64("http_status");
    let has_html = payload.get_bool("has_html").unwrap_or(false);
    let source_label = payload.get_str("source_label").unwrap_or("");

    if structured {
        if matches!(
            reason,
            "browser_policy_unenforceable" | "policy_unavailable"
        ) {
            return JsonValue::Object(vec![
                ("action".into(), j_str("abort")),
                ("log_kind".into(), j_str("policy_refused")),
            ]);
        }
        if matches!(kind, "denied" | "unavailable" | "file_handoff" | "empty") {
            return JsonValue::Object(vec![
                ("action".into(), j_str("abort")),
                ("log_kind".into(), j_str("kind_refused")),
            ]);
        }
    }
    if has_html && status.is_none_or(|s| (200..300).contains(&s)) {
        let mark_unknown = structured && status.is_none();
        let source = if mark_unknown {
            format!("{source_label} (via browser; HTTP status unknown)")
        } else {
            format!("{source_label} (via browser)")
        };
        return JsonValue::Object(vec![
            ("action".into(), j_str("parse")),
            ("source".into(), j_str(source)),
            ("mark_unknown".into(), j_bool(mark_unknown)),
        ]);
    }
    if status.is_some() {
        return JsonValue::Object(vec![
            ("action".into(), j_str("abort")),
            ("log_kind".into(), j_str("non_2xx")),
        ]);
    }
    JsonValue::Object(vec![
        ("action".into(), j_str("unavailable")),
        ("log_kind".into(), j_str("none")),
    ])
}

// ── Proxy URL detection & site search normalization ──────────────────────────

pub fn detect_proxy_urls(payload: &JsonValue) -> JsonValue {
    let explicit = payload.get_str("explicit_url").unwrap_or("");
    let env_vals = json_str_list(payload.get("env_values"));
    let fallbacks = json_str_list(payload.get("fallback_urls"));

    let primary = if !explicit.is_empty() {
        explicit.to_string()
    } else {
        env_vals
            .into_iter()
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    };

    let mut urls: Vec<String> = Vec::new();
    if !primary.is_empty() {
        urls.push(primary.clone());
    }
    for u in fallbacks {
        let t = u.trim();
        if !t.is_empty() && !urls.iter().any(|x| x == t) {
            urls.push(t.to_string());
        }
    }
    JsonValue::Object(vec![
        ("primary".into(), j_str(primary)),
        ("urls".into(), j_str_vec(&urls)),
    ])
}

pub fn normalize_site_search_results(payload: &JsonValue) -> JsonValue {
    let Some(items) = payload.get_array("items") else {
        return JsonValue::Array(Vec::new());
    };
    let source_id = payload.get_str("source_id").unwrap_or("");
    let source_name = payload.get_str("source_name").unwrap_or("");
    let max_results = payload.get_i64("max_results").unwrap_or(10).max(1) as usize;
    let default_source = if source_name.is_empty() {
        source_id
    } else {
        source_name
    };

    let mut out = Vec::new();
    for item in items {
        let Some(entries) = item.as_object() else {
            continue;
        };
        let title = item.get_str("title").unwrap_or("").trim();
        let url = item.get_str("url").unwrap_or("").trim();
        if title.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
            continue;
        }
        let mut meta_fields: Vec<(String, JsonValue)> = item
            .get("metadata")
            .and_then(JsonValue::as_object)
            .map(|m| m.to_vec())
            .unwrap_or_default();
        if !meta_fields.iter().any(|(k, _)| k == "site_source") {
            meta_fields.push(("site_source".into(), j_str(source_id)));
        }
        let snippet_raw = item.get_str("snippet").unwrap_or("");
        let src = item
            .get_str("source")
            .filter(|s| !s.is_empty())
            .unwrap_or(default_source);

        let mut row: Vec<(String, JsonValue)> = entries
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "title" | "url" | "snippet" | "source" | "metadata"
                )
            })
            .cloned()
            .collect();
        row.push(("title".into(), j_str(take_chars(title, 500))));
        row.push(("url".into(), j_str(url)));
        row.push(("snippet".into(), j_str(take_chars(snippet_raw, 2000))));
        row.push(("source".into(), j_str(src)));
        row.push(("metadata".into(), JsonValue::Object(meta_fields)));
        out.push(JsonValue::Object(row));
        if out.len() >= max_results {
            break;
        }
    }
    JsonValue::Array(out)
}

// ── XHS, SearXNG, Gateway helpers ────────────────────────────────────────────

pub fn xhs_analyze_outcome(payload: &JsonValue) -> JsonValue {
    let via = payload.get_str("via").unwrap_or("");
    let items = payload.get_array("items").unwrap_or(&[]);
    let probe = payload.get("probe");
    let max_results = payload.get_i64("max_results").unwrap_or(10).max(0) as usize;
    let has_pinned = payload.get_bool("has_pinned").unwrap_or(false);

    let anchors = probe.and_then(|p| p.get_i64("anchors")).unwrap_or(0);
    let page_title = probe.and_then(|p| p.get_str("title")).unwrap_or("");
    let drift = matches!(via, "browser" | "native") && items.is_empty() && anchors > 0;
    let drift_evidence = if drift {
        JsonValue::Object(vec![
            ("transport".into(), j_str(via)),
            ("anchors".into(), j_int(anchors)),
            ("page_title".into(), j_str(page_title)),
            (
                "knowledge".into(),
                j_str(if has_pinned { "pinned" } else { "builtin" }),
            ),
        ])
    } else {
        JsonValue::Null
    };

    let normalized = if items.is_empty() {
        Vec::new()
    } else {
        engine_ops::xhs_normalize_items(items, max_results)
    };
    JsonValue::Object(vec![
        ("drift".into(), j_bool(drift)),
        ("anchors".into(), j_int(anchors)),
        ("page_title".into(), j_str(page_title)),
        ("drift_evidence".into(), drift_evidence),
        ("results".into(), JsonValue::Array(normalized)),
    ])
}

pub fn searxng_merge_candidates(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let rows = payload.get_array("rows").unwrap_or(&[]);
    let existing = payload.get_array("existing").unwrap_or(&[]);
    let max_results = payload.get_i64("max_results").unwrap_or(6).max(0) as usize;
    let scopes = query_plan::site_scopes(query);

    let scoped: Vec<&JsonValue> = rows
        .iter()
        .filter(|r| query_plan::matches_site_constraints(r.get_str("url").unwrap_or(""), &scopes))
        .collect();
    if scoped.is_empty() {
        return JsonValue::Object(vec![
            ("scoped_empty".into(), j_bool(true)),
            ("strong".into(), j_bool(false)),
            ("rows".into(), JsonValue::Array(Vec::new())),
        ]);
    }
    let strong = scoped.iter().any(|r| {
        let rf = RowFields {
            title: r.get_str("title").unwrap_or(""),
            snippet: r.get_str("snippet").unwrap_or(""),
            url: r.get_str("url").unwrap_or(""),
            full_content: r.get_str("full_content").unwrap_or(""),
            source: r.get_str("source").unwrap_or(""),
        };
        quality::classify_relevance(&rf, query).status == "lexical_match"
    });
    if strong {
        let mut combined = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for r in scoped.into_iter().chain(existing.iter()) {
            let key = urlkey::canonical_url_key(r.get_str("url").unwrap_or(""));
            if seen.insert(key) {
                combined.push(r.clone());
                if combined.len() >= max_results {
                    break;
                }
            }
        }
        return JsonValue::Object(vec![
            ("scoped_empty".into(), j_bool(false)),
            ("strong".into(), j_bool(true)),
            ("rows".into(), JsonValue::Array(combined)),
        ]);
    }
    let mut updated: Vec<JsonValue> = existing.to_vec();
    let mut seen: HashSet<String> = updated
        .iter()
        .map(|r| urlkey::canonical_url_key(r.get_str("url").unwrap_or("")))
        .collect();
    for r in scoped {
        if updated.len() >= max_results {
            break;
        }
        let key = urlkey::canonical_url_key(r.get_str("url").unwrap_or(""));
        if seen.insert(key) {
            updated.push(r.clone());
        }
    }
    JsonValue::Object(vec![
        ("scoped_empty".into(), j_bool(false)),
        ("strong".into(), j_bool(false)),
        ("rows".into(), JsonValue::Array(updated)),
    ])
}

pub fn gateway_normalize_byok_results(payload: &JsonValue) -> Result<JsonValue, String> {
    let provider = payload.get_str("provider").unwrap_or("");
    let raw_text = payload.get_str("raw_text").unwrap_or("");
    let max_results = payload.get_i64("max_results").unwrap_or(10).max(1) as usize;
    let tag = payload.get_str("tag").unwrap_or("");
    let api_key = payload.get_str("api_key").unwrap_or("");

    let parsed =
        providers_api::parse_provider_response(provider, raw_text, max_results).map_err(|e| {
            format!(
                "{tag} invalid payload: {}",
                engine_ops::gateway_safe_message(&e, api_key, 160)
            )
        })?;

    let mut out = Vec::with_capacity(parsed.len());
    for row in parsed {
        let mut fields =
            match engine_ops::make_result(&row.title, &row.snippet, &row.url, tag, 200, 500) {
                JsonValue::Object(f) => f,
                _ => Vec::new(),
            };
        let snippet_len = fields
            .iter()
            .find(|(k, _)| k == "snippet")
            .and_then(|(_, v)| v.as_str())
            .map_or(0, |s| s.chars().count());
        if !row.published_date.is_empty() {
            let norm = engine_ops::gateway_published_date(&row.published_date);
            let pub_date = if norm.is_empty() {
                row.published_date
            } else {
                norm
            };
            fields.push(("published_date".into(), j_str(pub_date)));
        }
        if !row.full_content.is_empty() {
            let body = engine_ops::gateway_clean_body(&row.full_content);
            let blen = body.chars().count();
            if blen >= MIN_PROVIDER_CONTENT_CHARS && blen > snippet_len {
                fields.push(("full_content".into(), j_str(body)));
            }
        }
        out.push(JsonValue::Object(fields));
    }
    Ok(JsonValue::Array(out))
}

// ── Dedup: attach_similar_snippets plan ──────────────────────────────────────

pub fn attach_similar_snippets_plan(payload: &JsonValue) -> JsonValue {
    let results = payload.get_array("results").unwrap_or(&[]);
    let groups = payload.get_array("groups").unwrap_or(&[]);
    let max_candidates = payload.get_i64("max_candidates").unwrap_or(0).max(0) as usize;
    let excluded = json_str_list(payload.get("excluded_urls"));

    let mut by_url: HashMap<String, usize> = HashMap::new();
    for (g_idx, grp) in groups.iter().enumerate() {
        for row in grp.as_array().unwrap_or(&[]) {
            if let Some(u) = row.get_str("url") {
                by_url.insert(u.to_string(), g_idx);
            }
        }
    }

    let mut seen: HashSet<String> = excluded.into_iter().collect();
    for res in results {
        if let Some(u) = res.get_str("url") {
            seen.insert(u.to_string());
        }
        for d in json_str_list(res.get("duplicate_urls")) {
            seen.insert(d);
        }
    }

    let mut claimed: HashSet<usize> = HashSet::new();
    let mut pending: Vec<(usize, Vec<&JsonValue>)> = Vec::new();
    for (r_idx, res) in results.iter().enumerate() {
        let u = res.get_str("url").unwrap_or("");
        let Some(&g_idx) = by_url.get(u) else {
            continue;
        };
        if !claimed.insert(g_idx) {
            continue;
        }
        let rows: Vec<&JsonValue> = groups[g_idx]
            .as_array()
            .unwrap_or(&[])
            .iter()
            .filter(|row| {
                let ru = row.get_str("url").unwrap_or("");
                !seen.contains(ru)
            })
            .collect();
        pending.push((r_idx, rows));
    }

    let mut attached: HashMap<usize, Vec<JsonValue>> = HashMap::new();
    let mut remaining = max_candidates;
    let max_len = pending.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
    'outer: for index in 0..max_len {
        if remaining == 0 {
            break;
        }
        for &(r_idx, ref rows) in &pending {
            if index >= rows.len() {
                continue;
            }
            let row = rows[index];
            let ru = row.get_str("url").unwrap_or("");
            if seen.contains(ru) {
                continue;
            }
            let mut rel_fields = Vec::new();
            for key in [
                "url",
                "title",
                "snippet",
                "source",
                "source_rank",
                "relevance",
            ] {
                if let Some(val) = row.get(key) {
                    rel_fields.push((key.into(), val.clone()));
                }
            }
            attached
                .entry(r_idx)
                .or_default()
                .push(JsonValue::Object(rel_fields));
            seen.insert(ru.to_string());
            remaining -= 1;
            if remaining == 0 {
                break 'outer;
            }
        }
    }

    let mut updates = Vec::new();
    for &(r_idx, ref rows) in &pending {
        let sims = attached.remove(&r_idx).unwrap_or_default();
        let omitted = rows
            .iter()
            .filter(|row| !seen.contains(row.get_str("url").unwrap_or("")))
            .count();
        if !sims.is_empty() || omitted > 0 {
            updates.push(JsonValue::Object(vec![
                ("index".into(), j_usize(r_idx)),
                ("similar_snippets".into(), JsonValue::Array(sims)),
                ("omitted".into(), j_usize(omitted)),
            ]));
        }
    }
    JsonValue::Array(updates)
}

// ── CandidateAccumulator step in Rust ────────────────────────────────────────

fn serp_rank_order(status: &str) -> u8 {
    match status {
        "lexical_match" => 2,
        "weak_match" => 1,
        _ => 0,
    }
}

fn relevance_evidence_json(ev: &quality::RelevanceEvidence) -> JsonValue {
    let src = |s: &quality::SourceEvidence| {
        let mut f = vec![
            ("status".into(), j_str(&s.status)),
            ("matched_terms".into(), j_str_vec(&s.matched_terms)),
            ("query_terms".into(), j_str_vec(&s.query_terms)),
            ("coverage".into(), j_f64(s.coverage)),
            ("matched_subjects".into(), j_str_vec(&s.matched_subjects)),
        ];
        if s.query_echo_only {
            f.push(("query_echo_only".into(), j_bool(true)));
        }
        JsonValue::Object(f)
    };
    JsonValue::Object(vec![
        ("status".into(), j_str(&ev.status)),
        ("query_terms".into(), j_str_vec(&ev.query_terms)),
        ("matched_terms".into(), j_str_vec(&ev.matched_terms)),
        ("coverage".into(), j_f64(ev.coverage)),
        (
            "sources".into(),
            JsonValue::Object(vec![
                ("serp".into(), src(&ev.serp)),
                ("body".into(), src(&ev.body)),
            ]),
        ),
        ("links".into(), src(&ev.links)),
        ("body_present".into(), j_bool(ev.body_present)),
        ("cross_language".into(), j_bool(ev.cross_language)),
        ("provider".into(), j_str(&ev.provider)),
        ("query".into(), j_str(&ev.query)),
    ])
}

pub fn accumulate_batch_step(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let engine_tag = payload.get_str("engine_tag").unwrap_or("");
    let fetch_pages = payload.get_bool("fetch_pages").unwrap_or(true);
    let max_chars = payload.get_i64("max_chars").unwrap_or(60_000).max(0) as usize;
    let skip_domains = json_str_list(payload.get("skip_domains"));
    let scopes: Vec<SiteScope> = payload
        .get_array("scopes")
        .unwrap_or(&[])
        .iter()
        .map(|s| SiteScope {
            excluded: s.get_bool("excluded").unwrap_or(false),
            scope: s.get_str("scope").unwrap_or("").to_string(),
        })
        .collect();

    // Existing state keyed by canonical URL -> current metadata
    let mut existing: HashMap<String, JsonValue> = HashMap::new();
    if let Some(entries) = payload.get("existing").and_then(JsonValue::as_object) {
        for (k, v) in entries {
            existing.insert(k.clone(), v.clone());
        }
    }

    let batch = payload.get_array("batch").unwrap_or(&[]);
    let mut constraint_rejected = 0usize;
    let mut blocklist_rejected = 0usize;
    let mut admitted_batch: Vec<JsonValue> = Vec::new();
    let mut actions: Vec<JsonValue> = Vec::new();

    for (idx0, row) in batch.iter().enumerate() {
        let rank = idx0 + 1;
        let url = row.get_str("url").unwrap_or("");
        if !query_plan::matches_site_constraints(url, &scopes) {
            constraint_rejected += 1;
            continue;
        }
        if safety::url_is_blocked(url, &skip_domains) {
            blocklist_rejected += 1;
            continue;
        }

        let mut summary = Vec::new();
        for k in ["url", "title", "source"] {
            if let Some(v) = row.get(k) {
                summary.push((k.into(), v.clone()));
            }
        }
        admitted_batch.push(JsonValue::Object(summary));

        let raw_fc = row.get_str("full_content").unwrap_or("");
        let trimmed_fc = if !raw_fc.is_empty() && fetch_pages {
            take_chars(raw_fc, max_chars).to_string()
        } else {
            String::new()
        };

        let title = row.get_str("title").unwrap_or("");
        let snippet = row.get_str("snippet").unwrap_or("");
        let row_source = row.get_str("source").unwrap_or("");
        let rf = RowFields {
            title,
            snippet,
            url,
            full_content: &trimmed_fc,
            source: row_source,
        };
        let mut ev = quality::classify_relevance(&rf, query);
        ev.provider = row_source.to_string();
        ev.query = query.to_string();
        let incoming_serp = ev.serp.status.clone();
        let key = urlkey::canonical_url_key(url);

        let src_label = if !engine_tag.is_empty() {
            engine_tag.to_string()
        } else if !row_source.is_empty() {
            row_source.to_string()
        } else {
            "Unknown".to_string()
        };

        if let Some(cur) = existing.get_mut(&key) {
            let mut sources = json_str_list(cur.get("sources"));
            if sources.is_empty() {
                let fallback = cur
                    .get_str("source")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unknown")
                    .to_string();
                sources.push(fallback);
            }
            let mut rrf = cur.get_f64("rrf_score").unwrap_or(0.0);
            if !sources.contains(&src_label) {
                sources.push(src_label.clone());
                rrf += 1.0 / (RRF_RANK_OFFSET + rank as f64);
            }
            let cur_ec = cur.get_i64("engine_count").unwrap_or(1).max(1) as usize;
            let row_ec = row.get_i64("engine_count").unwrap_or(1).max(1) as usize;
            let engine_count = sources.len().max(cur_ec).max(row_ec);

            let cur_serp = cur.get_str("serp_status").unwrap_or("unverified");
            let replace_serp = serp_rank_order(&incoming_serp) > serp_rank_order(cur_serp);

            let new_title = if replace_serp {
                title.to_string()
            } else {
                cur.get_str("title").unwrap_or("").to_string()
            };
            let new_snippet = if replace_serp {
                snippet.to_string()
            } else {
                cur.get_str("snippet").unwrap_or("").to_string()
            };
            let new_source = if replace_serp {
                if row_source.is_empty() {
                    src_label.clone()
                } else {
                    row_source.to_string()
                }
            } else {
                cur.get_str("source").unwrap_or("").to_string()
            };
            let cur_fc = cur.get_str("full_content").unwrap_or("");
            let adopt_fc = !trimmed_fc.is_empty() && cur_fc.is_empty();
            let new_fc = if adopt_fc {
                trimmed_fc.clone()
            } else {
                cur_fc.to_string()
            };

            let kept_rf = RowFields {
                title: &new_title,
                snippet: &new_snippet,
                url: cur.get_str("url").unwrap_or(url),
                full_content: &new_fc,
                source: &new_source,
            };
            let mut kept_ev = quality::classify_relevance(&kept_rf, query);
            kept_ev.provider = new_source.clone();
            kept_ev.query = query.to_string();
            let kept_serp = kept_ev.serp.status.clone();

            *cur = JsonValue::Object(vec![
                ("url".into(), j_str(cur.get_str("url").unwrap_or(url))),
                ("title".into(), j_str(&new_title)),
                ("snippet".into(), j_str(&new_snippet)),
                ("source".into(), j_str(&new_source)),
                ("sources".into(), j_str_vec(&sources)),
                ("engine_count".into(), j_usize(engine_count)),
                ("rrf_score".into(), j_f64(rrf)),
                ("full_content".into(), j_str(&new_fc)),
                ("serp_status".into(), j_str(&kept_serp)),
            ]);

            let mut patch = vec![
                ("sources".into(), j_str_vec(&sources)),
                ("engine_count".into(), j_usize(engine_count)),
                ("rrf_score".into(), j_f64(rrf)),
                ("relevance".into(), j_str(&kept_ev.status)),
                (
                    "relevance_evidence".into(),
                    relevance_evidence_json(&kept_ev),
                ),
            ];
            if replace_serp {
                patch.push(("source".into(), j_str(&new_source)));
                patch.push(("source_rank".into(), j_usize(rank)));
            }
            if adopt_fc {
                patch.push(("full_content".into(), j_str(&new_fc)));
            }
            actions.push(JsonValue::Object(vec![
                ("kind".into(), j_str("merge")),
                ("batch_index".into(), j_usize(idx0)),
                ("key".into(), j_str(&key)),
                ("replace_serp".into(), j_bool(replace_serp)),
                ("patch".into(), JsonValue::Object(patch)),
            ]));
        } else {
            let mut sources = Vec::new();
            for s in json_str_list(row.get("sources"))
                .into_iter()
                .chain(std::iter::once(src_label))
            {
                if !sources.contains(&s) {
                    sources.push(s);
                }
            }
            let row_ec = row.get_i64("engine_count").unwrap_or(1).max(1) as usize;
            let engine_count = sources.len().max(row_ec);
            let rrf =
                row.get_f64("rrf_score").unwrap_or(0.0) + 1.0 / (RRF_RANK_OFFSET + rank as f64);

            existing.insert(
                key.clone(),
                JsonValue::Object(vec![
                    ("url".into(), j_str(url)),
                    ("title".into(), j_str(title)),
                    ("snippet".into(), j_str(snippet)),
                    ("source".into(), j_str(row_source)),
                    ("sources".into(), j_str_vec(&sources)),
                    ("engine_count".into(), j_usize(engine_count)),
                    ("rrf_score".into(), j_f64(rrf)),
                    ("full_content".into(), j_str(&trimmed_fc)),
                    ("serp_status".into(), j_str(&incoming_serp)),
                ]),
            );

            let mut patch = vec![
                ("sources".into(), j_str_vec(&sources)),
                ("engine_count".into(), j_usize(engine_count)),
                ("rrf_score".into(), j_f64(rrf)),
                ("source_rank".into(), j_usize(rank)),
                ("relevance".into(), j_str(&ev.status)),
                ("relevance_evidence".into(), relevance_evidence_json(&ev)),
            ];
            if !raw_fc.is_empty() && fetch_pages {
                patch.push(("full_content".into(), j_str(&trimmed_fc)));
            }
            actions.push(JsonValue::Object(vec![
                ("kind".into(), j_str("new")),
                ("batch_index".into(), j_usize(idx0)),
                ("key".into(), j_str(&key)),
                (
                    "drop_full_content".into(),
                    j_bool(!raw_fc.is_empty() && !fetch_pages),
                ),
                ("patch".into(), JsonValue::Object(patch)),
            ]));
        }
    }

    JsonValue::Object(vec![
        ("constraint_rejected".into(), j_usize(constraint_rejected)),
        ("blocklist_rejected".into(), j_usize(blocklist_rejected)),
        ("admitted_batch".into(), JsonValue::Array(admitted_batch)),
        ("actions".into(), JsonValue::Array(actions)),
    ])
}

// ── Ranking with full IDNA support ───────────────────────────────────────────

pub fn rank_candidates_full(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let top_k = payload.get_i64("top_k").unwrap_or(6).max(0) as usize;
    let rows = payload.get_array("candidates").unwrap_or(&[]);
    let semantic_scores: Option<Vec<f64>> = payload
        .get_array("semantic_scores")
        .map(|arr| arr.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect());
    if rows.is_empty() || top_k == 0 {
        return JsonValue::Object(vec![
            ("indices".into(), JsonValue::Array(Vec::new())),
            ("scores_str".into(), j_str("")),
            ("diversified".into(), j_bool(false)),
            ("fuse_snippet_ranks".into(), j_bool(false)),
        ]);
    }
    let candidates: Vec<SearchCandidate> = rows
        .iter()
        .map(|v| {
            let raw_url = v.get_str("url").unwrap_or("");
            // Normalize non-ASCII IDNA hosts so Rust authority/entity diversification handles them.
            let url = if authority::host_brand_labels(raw_url).is_none() {
                idna_ascii_url(raw_url).unwrap_or_else(|| raw_url.to_string())
            } else {
                raw_url.to_string()
            };
            SearchCandidate {
                title: v.get_str("title").unwrap_or("").to_string(),
                snippet: v.get_str("snippet").unwrap_or("").to_string(),
                url,
                source: v.get_str("source").unwrap_or("").to_string(),
                sources: Vec::new(),
                upstream_engines: Vec::new(),
                duplicate_urls: Vec::new(),
                full_content: v.get_str("full_content").unwrap_or("").to_string(),
                published_date: String::new(),
                publish_date: String::new(),
                modified_date: String::new(),
                retrieved_at: String::new(),
                fetch_status: String::new(),
                engine_count: v.get_i64("engine_count").map_or(1, |n| n.max(1) as usize),
                rrf_score: v.get_f64("rrf_score").unwrap_or(0.0),
                source_rank: None,
                relevance: String::new(),
                relevance_evidence: None,
                similar_snippets: Vec::new(),
                similar_snippets_omitted: 0,
            }
        })
        .collect();

    let indices =
        fusion::rank_candidate_indices(query, &candidates, top_k, semantic_scores.as_deref())
            .unwrap_or_default();
    let fuse_snippet_ranks = !candidates.iter().any(|c| !c.full_content.is_empty())
        && candidates.iter().any(|c| c.rrf_score != 0.0);
    JsonValue::Object(vec![
        (
            "indices".into(),
            JsonValue::Array(indices.into_iter().map(j_usize).collect()),
        ),
        ("fuse_snippet_ranks".into(), j_bool(fuse_snippet_ranks)),
    ])
}

// ── Vertical metadata, detectors, planners, and formatters ───────────────────

pub fn vertical_domain_meta() -> JsonValue {
    let entry = |domain: &str, purpose: &str, when: &str, examples: &[&str]| {
        (
            domain.to_string(),
            JsonValue::Object(vec![
                ("purpose".into(), j_str(purpose)),
                ("when_to_use".into(), j_str(when)),
                (
                    "examples".into(),
                    JsonValue::Array(examples.iter().map(|s| j_str(*s)).collect()),
                ),
            ]),
        )
    };
    JsonValue::Object(vec![
        entry(
            "academic",
            "Papers, citations and related work.",
            "Any research/paper query. Works with FREE-TEXT topics: \
             an arXiv ID → arXiv + OpenAlex fallback + citations; \
             a DOI → CrossRef + OpenAlex; \"trending/daily\" → Hugging \
             Face Papers; otherwise free text → HF keyword search + \
             Semantic Scholar / OpenAlex in parallel.",
            &["2301.07041", "papers related to Mamba", "hf daily papers"],
        ),
        entry(
            "code",
            "Packages, repositories, and developer Q&A.",
            "Works with BOTH exact package/repo identifiers \
             (PyPI, npm, crates.io, GitHub owner/repo) AND free-text \
             coding/library queries (searches GitHub repositories + \
             Stack Overflow Q&A via official APIs).",
            &[
                "pypi:requests",
                "crates:tokio",
                "github:facebook/react",
                "Python asyncio TaskGroup cancellation",
            ],
        ),
        entry(
            "news",
            "Breaking and recent news headlines with publication dates.",
            "Any current-events, breaking-news, release, or recent \
             development query (keyless Google News + Bing News RSS, \
             auto EN/ZH locale).",
            &["AI chip export controls", "2026年新能源汽车销量"],
        ),
        entry(
            "reference",
            "Encyclopedia definitions, concepts, history, and entities.",
            "Background knowledge, definitions, biographies, or \
             structured overview of an entity/concept via official \
             Wikipedia EN/ZH API.",
            &["Retrieval-augmented generation", "量化宽松"],
        ),
        entry(
            "finance",
            "Live quote and recent price history.",
            "Needs a ticker symbol.",
            &["AAPL", "$TSLA"],
        ),
        entry(
            "security",
            "Vulnerability details from NVD/NIST.",
            "Needs a CVE ID.",
            &["CVE-2024-1234"],
        ),
        entry(
            "network",
            "IP geolocation and owning organisation.",
            "Needs an IP address.",
            &["8.8.8.8"],
        ),
        entry(
            "travel",
            "Real bookable travel inventory — flights and hotels with live prices.",
            "A trip query naming places and dates. Flights need an \
             origin, a destination and a date; hotels need a place \
             and a check-in date. Dates in the past are rejected \
             without a request.",
            &[
                "8月3日北京到上海的机票",
                "三亚 8/3-8/5 酒店",
                "flights from Hangzhou to Chengdu next Tuesday",
            ],
        ),
    ])
}

pub fn vertical_describe_domains(payload: &JsonValue) -> JsonValue {
    let available_only = payload.get_bool("available_only").unwrap_or(true);
    let domain_types = payload
        .get("domain_types")
        .and_then(JsonValue::as_object)
        .unwrap_or(&[]);
    let available_by_domain = payload.get("available_by_domain");
    let type_meta = payload.get("type_meta");
    let meta_map = vertical_domain_meta();

    let mut out = Vec::new();
    for (domain, types_val) in domain_types {
        let types = json_str_list(Some(types_val));
        let usable = json_str_list(available_by_domain.and_then(|m| m.get(domain)));
        if available_only && usable.is_empty() {
            continue;
        }
        let mut fields: Vec<(String, JsonValue)> = meta_map
            .get(domain)
            .and_then(JsonValue::as_object)
            .map(|o| o.to_vec())
            .unwrap_or_default();
        let mut creds: Vec<String> = Vec::new();
        let mut requires = false;
        let mut unavailable: Vec<JsonValue> = Vec::new();
        for t in &types {
            let tm = type_meta.and_then(|m| m.get(t));
            let env = tm.and_then(|o| o.get_str("credential_env")).unwrap_or("");
            if tm
                .and_then(|o| o.get_bool("requires_credential"))
                .unwrap_or(false)
            {
                requires = true;
                if !env.is_empty() && !creds.iter().any(|c| c == env) {
                    creds.push(env.to_string());
                }
            }
            if !usable.iter().any(|u| u == t) {
                unavailable.push(JsonValue::Object(vec![
                    ("type".into(), j_str(t)),
                    ("credential_env".into(), j_str(env)),
                ]));
            }
        }
        creds.sort();
        fields.push(("domain".into(), j_str(domain)));
        fields.push(("types".into(), j_str_vec(&types)));
        fields.push(("available_types".into(), j_str_vec(&usable)));
        fields.push(("requires_credential".into(), j_bool(requires)));
        fields.push((
            "credential_env".into(),
            j_str(creds.first().map(String::as_str).unwrap_or("")),
        ));
        fields.push(("unavailable_types".into(), JsonValue::Array(unavailable)));
        out.push(JsonValue::Object(fields));
    }
    JsonValue::Array(out)
}

pub fn vertical_structured_items(payload: &JsonValue) -> JsonValue {
    let Some(record) = payload.get("record") else {
        return JsonValue::Array(Vec::new());
    };
    if record.as_object().is_none() {
        return JsonValue::Array(Vec::new());
    }
    if let Some(items) = record.get_array("items") {
        if !items.is_empty() {
            return JsonValue::Array(items.to_vec());
        }
    }
    let content = record.get_str("content").unwrap_or("");
    let title = content
        .lines()
        .next()
        .map(|l| l.trim_start_matches(['#', ' ']).trim())
        .filter(|s| !s.is_empty())
        .or_else(|| record.get_str("source").filter(|s| !s.is_empty()))
        .or_else(|| record.get_str("type").filter(|s| !s.is_empty()))
        .unwrap_or("Result");
    JsonValue::Array(vec![JsonValue::Object(vec![
        ("title".into(), j_str(title)),
        ("snippet".into(), j_str("")),
        ("url".into(), j_str("")),
        ("type".into(), j_str(record.get_str("type").unwrap_or(""))),
    ])])
}

pub fn vertical_plan_news_rss(query: &str) -> JsonValue {
    let q = query.trim();
    if q.is_empty() {
        return JsonValue::Null;
    }
    let is_zh = query_plan::is_cjk_query(q);
    let g_params = if is_zh {
        vec![
            ("q".into(), j_str(q)),
            ("hl".into(), j_str("zh-CN")),
            ("gl".into(), j_str("CN")),
            ("ceid".into(), j_str("CN:zh-Hans")),
        ]
    } else {
        vec![
            ("q".into(), j_str(q)),
            ("hl".into(), j_str("en-US")),
            ("gl".into(), j_str("US")),
            ("ceid".into(), j_str("US:en")),
        ]
    };
    let b_params = vec![
        ("q".into(), j_str(q)),
        ("format".into(), j_str("rss")),
        ("mkt".into(), j_str(if is_zh { "zh-CN" } else { "en-US" })),
    ];
    JsonValue::Array(vec![
        JsonValue::Object(vec![
            ("label".into(), j_str("Google News")),
            ("url".into(), j_str("https://news.google.com/rss/search")),
            ("params".into(), JsonValue::Object(g_params)),
        ]),
        JsonValue::Object(vec![
            ("label".into(), j_str("Bing News")),
            ("url".into(), j_str("https://www.bing.com/news/search")),
            ("params".into(), JsonValue::Object(b_params)),
        ]),
    ])
}

pub fn vertical_format_openalex_academic(payload: &JsonValue) -> JsonValue {
    let target = payload.get_str("target").unwrap_or("");
    let mode = payload.get_str("mode").unwrap_or("related");
    let body = payload.get_str("body").unwrap_or("");
    let works = structured::parse_openalex_works(body, 15);
    if works.is_empty() {
        return JsonValue::Null;
    }
    let heading = if mode == "citations" {
        format!("## Papers citing \"{target}\" (OpenAlex)")
    } else {
        format!("## Papers related to \"{target}\" (OpenAlex)")
    };
    let mut parts = vec![heading, String::new()];
    let mut items = Vec::with_capacity(works.len());
    for w in works {
        let mut line = format!(
            "- **{}** ({}, cited {}×)",
            w.title,
            w.year,
            format_commas_i64(w.citations)
        );
        if !w.url.is_empty() {
            line.push_str(&format!("\n  {}", w.url));
        }
        parts.push(line);
        items.push(JsonValue::Object(vec![
            ("title".into(), j_str(&w.title)),
            ("snippet".into(), j_str(take_chars(&w.abstract_text, 240))),
            ("url".into(), j_str(&w.url)),
            ("year".into(), j_str(&w.year)),
            ("citations".into(), j_int(w.citations)),
            ("arxiv_id".into(), j_str(&w.arxiv_id)),
            ("type".into(), j_str("semantic_scholar")),
            ("source".into(), j_str("OpenAlex")),
        ]));
    }
    JsonValue::Object(vec![
        ("domain".into(), j_str("academic")),
        ("type".into(), j_str("semantic_scholar")),
        ("identifier".into(), j_str(target)),
        ("content".into(), j_str(parts.join("\n"))),
        ("source".into(), j_str("OpenAlex")),
        ("items".into(), JsonValue::Array(items)),
    ])
}

pub fn vertical_format_code_free_text(payload: &JsonValue) -> JsonValue {
    let query = payload.get_str("query").unwrap_or("");
    let gh_body = payload.get_str("gh_body").unwrap_or("");
    let so_body = payload.get_str("so_body").unwrap_or("");
    let mut items: Vec<JsonValue> = Vec::new();
    let mut parts = vec![format!("## Developer Search: \"{query}\""), String::new()];

    if !gh_body.is_empty() {
        let gh_items = vertical_parsers::parse_github_search_repos(gh_body, 6).unwrap_or_default();
        if !gh_items.is_empty() {
            parts.push("### Top GitHub Repositories".to_string());
            for it in gh_items {
                parts.push(format!(
                    "- **{}** — {}\n  {}",
                    it.title,
                    take_chars(&it.snippet, 180),
                    it.url
                ));
                items.push(JsonValue::Object(vec![
                    ("title".into(), j_str(&it.title)),
                    ("snippet".into(), j_str(&it.snippet)),
                    ("url".into(), j_str(&it.url)),
                    ("type".into(), j_str(&it.item_type)),
                    ("source".into(), j_str(&it.source)),
                ]));
            }
        }
    }

    if !so_body.is_empty() {
        let so_items = vertical_parsers::parse_stackoverflow_search(so_body, 6).unwrap_or_default();
        if !so_items.is_empty() {
            parts.push("\n### Stack Overflow Questions".to_string());
            for it in so_items {
                parts.push(format!("- **{}** ({})\n  {}", it.title, it.snippet, it.url));
                items.push(JsonValue::Object(vec![
                    ("title".into(), j_str(&it.title)),
                    ("snippet".into(), j_str(&it.snippet)),
                    ("url".into(), j_str(&it.url)),
                    ("type".into(), j_str(&it.item_type)),
                    ("source".into(), j_str(&it.source)),
                ]));
            }
        }
    }

    if items.is_empty() {
        return JsonValue::Null;
    }
    JsonValue::Object(vec![
        ("domain".into(), j_str("code")),
        ("type".into(), j_str("github")),
        ("identifier".into(), j_str(query)),
        ("content".into(), j_str(parts.join("\n"))),
        ("source".into(), j_str("GitHub + Stack Overflow")),
        ("items".into(), JsonValue::Array(items)),
    ])
}

pub fn vertical_travel_meta(kind: &str) -> JsonValue {
    match kind {
        "flight" => JsonValue::Object(vec![
            (
                "purpose".into(),
                j_str(
                    "Real bookable flight inventory — airport/city code lookup plus \
                     priced itineraries across 500+ airlines.",
                ),
            ),
            (
                "when_to_use".into(),
                j_str(
                    "A query naming an origin, a destination and a travel date \
                     (e.g. \"8月3日北京到上海的机票\", \"flights from Hangzhou to \
                     Chengdu next Tuesday\").",
                ),
            ),
            (
                "examples".into(),
                JsonValue::Array(vec![
                    j_str("8月3日北京到上海的机票"),
                    j_str("下周二杭州飞成都 2大1小 商务舱"),
                    j_str("round trip flights from Shanghai to Tokyo 8/3-8/8"),
                ]),
            ),
            ("requires_credential".into(), j_bool(false)),
            ("credential_env".into(), j_str("ROLLINGGO_API_KEY")),
        ]),
        "hotel" => JsonValue::Object(vec![
            (
                "purpose".into(),
                j_str(
                    "Real bookable hotel inventory with live lowest-price lookup \
                     (2M+ properties, 110k+ direct-contract).",
                ),
            ),
            (
                "when_to_use".into(),
                j_str(
                    "A query naming a place plus a stay date (e.g. \"上海外滩 8/3 \
                     住2晚 五星酒店\", \"hotels in Kyoto on 2026-08-03\").",
                ),
            ),
            (
                "examples".into(),
                JsonValue::Array(vec![
                    j_str("上海外滩附近后天入住的五星酒店"),
                    j_str("三亚 8/3-8/5 酒店"),
                    j_str("hotels in Kyoto on 2026-08-03 for 2 nights"),
                ]),
            ),
            ("requires_credential".into(), j_bool(false)),
            ("credential_env".into(), j_str("ROLLINGGO_API_KEY")),
        ]),
        _ => JsonValue::Object(Vec::new()),
    }
}

pub fn vertical_build_travel_args(payload: &JsonValue) -> JsonValue {
    let provider = payload.get_str("provider").unwrap_or("");
    let kind = payload.get_str("kind").unwrap_or("");
    let slots = payload.get("slots");
    let s_str = |k: &str| slots.and_then(|s| s.get_str(k)).unwrap_or("");
    let s_i64 = |k: &str, d: i64| slots.and_then(|s| s.get_i64(k)).unwrap_or(d);

    match (provider, kind) {
        ("rollinggo", "flight") => {
            let mut args = vec![
                ("adultNumber".into(), j_int(s_i64("adults", 1))),
                ("childNumber".into(), j_int(s_i64("children", 0))),
                ("cabinGrade".into(), j_str(s_str("cabin"))),
                ("tripType".into(), j_str(s_str("trip_type"))),
                ("fromDate".into(), j_str(s_str("from_date"))),
            ];
            if s_str("trip_type") == "ROUND_TRIP" && !s_str("ret_date").is_empty() {
                args.push(("retDate".into(), j_str(s_str("ret_date"))));
            }
            let o_city = payload.get_str("origin_city").unwrap_or("");
            let o_air = payload.get_str("origin_airport").unwrap_or("");
            if !o_city.is_empty() {
                args.push(("fromCity".into(), j_str(o_city)));
            } else {
                args.push(("fromAirport".into(), j_str(o_air)));
            }
            let d_city = payload.get_str("dest_city").unwrap_or("");
            let d_air = payload.get_str("dest_airport").unwrap_or("");
            if !d_city.is_empty() {
                args.push(("toCity".into(), j_str(d_city)));
            } else {
                args.push(("toAirport".into(), j_str(d_air)));
            }
            JsonValue::Object(args)
        }
        ("rollinggo", "hotel") => {
            let origin_q = s_str("origin_query");
            let place = s_str("place");
            let mut args = vec![
                (
                    "originQuery".into(),
                    j_str(if origin_q.is_empty() { place } else { origin_q }),
                ),
                ("place".into(), j_str(place)),
                ("placeType".into(), j_str(s_str("place_type"))),
                (
                    "checkInParam".into(),
                    JsonValue::Object(vec![
                        ("checkInDate".into(), j_str(s_str("check_in_date"))),
                        ("stayNights".into(), j_int(s_i64("stay_nights", 1))),
                    ]),
                ),
                ("size".into(), j_int(10)),
            ];
            if let Some(stars) = slots.and_then(|s| s.get_array("star_ratings")) {
                if !stars.is_empty() {
                    args.push((
                        "filterOptions".into(),
                        JsonValue::Object(vec![(
                            "starRatings".into(),
                            JsonValue::Array(stars.to_vec()),
                        )]),
                    ));
                }
            }
            JsonValue::Object(args)
        }
        ("flyai", "flight") => {
            let mut args = vec![
                ("origin".into(), j_str(s_str("from_text"))),
                ("destination".into(), j_str(s_str("to_text"))),
                ("depDate".into(), j_str(s_str("from_date"))),
            ];
            if s_str("trip_type") == "ROUND_TRIP" && !s_str("ret_date").is_empty() {
                args.push(("backDate".into(), j_str(s_str("ret_date"))));
            }
            let cabin_label = match s_str("cabin") {
                "PREMIUM_ECONOMY" => Some("超级经济舱"),
                "BUSINESS" => Some("商务舱"),
                "FIRST" => Some("头等舱"),
                _ => None,
            };
            if let Some(lbl) = cabin_label {
                args.push(("seatClassName".into(), j_str(lbl)));
            }
            JsonValue::Object(args)
        }
        ("flyai", "hotel") => {
            let check_in_s = s_str("check_in_date");
            let nights = s_i64("stay_nights", 1);
            let check_out_s = chrono::NaiveDate::parse_from_str(check_in_s, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.checked_add_signed(chrono::Duration::days(nights)))
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| check_in_s.to_string());
            let mut args = vec![
                ("destName".into(), j_str(s_str("place"))),
                ("checkInDate".into(), j_str(check_in_s)),
                ("checkOutDate".into(), j_str(check_out_s)),
                ("limit".into(), j_int(10)),
            ];
            if let Some(stars) = slots.and_then(|s| s.get_array("star_ratings")) {
                if !stars.is_empty() {
                    let joined = stars
                        .iter()
                        .filter_map(JsonValue::as_i64)
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    if !joined.is_empty() {
                        args.push(("hotelStars".into(), j_str(joined)));
                    }
                }
            }
            JsonValue::Object(args)
        }
        _ => JsonValue::Object(Vec::new()),
    }
}

// ── MCP metadata & config env parsing ────────────────────────────────────────

pub fn mcp_tool_metadata() -> JsonValue {
    JsonValue::Object(vec![
        ("instructions".into(), j_str(MCP_SERVER_INSTRUCTIONS)),
        ("web_search".into(), j_str(MCP_WEB_SEARCH_DESC)),
        ("fetch_page".into(), j_str(MCP_FETCH_PAGE_DESC)),
        ("verify_citations".into(), j_str(MCP_VERIFY_CITATIONS_DESC)),
        ("search_health".into(), j_str(MCP_HEALTH_DESC)),
        (
            "read_only_annotations".into(),
            JsonValue::Object(vec![
                ("readOnlyHint".into(), j_bool(true)),
                ("destructiveHint".into(), j_bool(false)),
                ("idempotentHint".into(), j_bool(true)),
                ("openWorldHint".into(), j_bool(true)),
            ]),
        ),
    ])
}

pub fn format_mcp_vertical_miss(payload: &JsonValue) -> String {
    let query = payload.get_str("query").unwrap_or("");
    let domains = json_str_list(payload.get("domains")).join(", ");
    format!(
        "No authoritative source matched {}. This means the \
         query carried no recognisable identifier — it does NOT mean \
         the subject does not exist. Use web_search instead. \
         Domains available here: {domains}.",
        py_repr_str(query)
    )
}

pub fn reject_multiprocess_msg(workers: i64) -> String {
    format!(
        "tofu-search-mcp refuses to start with --workers={workers}.\n\n\
         Its rate-limit throttle and circuit-breaker state are per-process \
         singletons. Running multiple workers multiplies this server's \
         request rate to every search engine while each worker still \
         believes it is respecting the configured interval -- the result is \
         engine-side rate-limiting that empties whole result batches.\n\n\
         Independent calls already scale through in-process demand threads."
    )
}

pub fn parse_config_env(payload: &JsonValue) -> Result<JsonValue, String> {
    let env_obj = payload
        .get("env")
        .and_then(JsonValue::as_object)
        .unwrap_or(&[]);
    let explicit: HashSet<String> = json_str_list(payload.get("explicit_keys"))
        .into_iter()
        .collect();
    let mut env_map: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in env_obj {
        if let Some(s) = v.as_str() {
            env_map.insert(k.as_str(), s);
        }
    }

    let specs: &[(&str, &str, &str)] = &[
        ("FETCH_TOP_N", "fetch_top_n", "int"),
        ("FETCH_TIMEOUT", "fetch_timeout", "int"),
        ("FETCH_MAX_CHARS_SEARCH", "fetch_max_chars_search", "int"),
        ("FETCH_MAX_CHARS_DIRECT", "fetch_max_chars_direct", "int"),
        ("FETCH_MAX_CHARS_PDF", "fetch_max_chars_pdf", "int"),
        ("FETCH_MAX_BYTES", "fetch_max_bytes", "int"),
        ("TOFU_SEARCH_DEADLINE_SECS", "search_deadline_secs", "int"),
        (
            "TOFU_SEARCH_FETCH_URL_DEADLINE_SECS",
            "fetch_url_deadline_secs",
            "int",
        ),
        ("TOFU_SEARCH_PROXY_URL", "proxy_url", "str"),
        (
            "TOFU_SEARCH_PROXY_DUAL_ATTEMPT",
            "proxy_dual_attempt",
            "bool",
        ),
        (
            "TOFU_SEARCH_PROXY_FALLBACK_URLS",
            "proxy_fallback_urls",
            "csv",
        ),
        ("TOFU_SEARCH_PROXY_RACE", "proxy_race", "bool"),
        (
            "TOFU_SEARCH_MIN_REQUEST_INTERVAL_MS",
            "min_request_interval_ms",
            "int",
        ),
        ("TOFU_SEARCH_SEARXNG_URL", "searxng_url", "str"),
        ("TOFU_SEARCH_SEARXNG_ENGINES", "searxng_engines", "str"),
        (
            "TOFU_SEARCH_MCP_CONTENT_BUDGET_CHARS",
            "mcp_content_budget_chars",
            "int",
        ),
        ("TOFU_SEARCH_GATEWAY_URL", "gateway_url", "str"),
        ("TOFU_SEARCH_GATEWAY_API_KEY", "gateway_api_key", "str"),
        ("TOFU_SEARCH_GATEWAY_SOURCES", "gateway_sources", "csv"),
        (
            "TOFU_SEARCH_GATEWAY_FULL_CONTENT",
            "gateway_full_content",
            "bool",
        ),
        (
            "TOFU_SEARCH_GATEWAY_TIMEOUT_SECS",
            "gateway_timeout_secs",
            "int",
        ),
        ("TOFU_SEARCH_FREE_ENGINES", "free_engines", "str"),
        ("TAVILY_API_KEY", "tavily_api_key", "str"),
        ("BRAVE_API_KEY", "brave_api_key", "str"),
        ("EXA_API_KEY", "exa_api_key", "str"),
        ("SERPER_API_KEY", "serper_api_key", "str"),
        ("BOCHA_API_KEY", "bocha_api_key", "str"),
        ("ROLLINGGO_API_KEY", "rollinggo_api_key", "str"),
        ("TOFU_XHS_MIN_INTERVAL_S", "xhs_min_interval_s", "float"),
        ("TOFU_XHS_CACHE_TTL_S", "xhs_cache_ttl_s", "int"),
        (
            "TOFU_XHS_BACKOFF_COOLDOWN_S",
            "xhs_backoff_cooldown_s",
            "int",
        ),
    ];

    let mut out: Vec<(String, JsonValue)> = Vec::new();
    for &(env_key, field, kind) in specs {
        if explicit.contains(field) {
            continue;
        }
        let Some(&raw) = env_map.get(env_key) else {
            continue;
        };
        let val = match kind {
            "int" => j_int(
                raw.trim()
                    .parse::<i64>()
                    .map_err(|_| format!("invalid literal for int() with base 10: '{}'", raw))?,
            ),
            "float" => j_f64(
                raw.trim()
                    .parse::<f64>()
                    .map_err(|_| format!("could not convert string to float: '{}'", raw))?,
            ),
            "bool" => j_bool(matches!(
                raw.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )),
            "csv" => {
                let items: Vec<String> = raw
                    .replace(',', " ")
                    .split_whitespace()
                    .map(String::from)
                    .collect();
                j_str_vec(&items)
            }
            _ => j_str(raw),
        };
        out.push((field.to_string(), val));
    }
    Ok(JsonValue::Object(out))
}

/// Dispatcher for `op = "search_ops"` / `"search-ops"`.
pub fn dispatch_search_ops(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "validate_search_request" => Ok(validate_search_request(payload)),
        "evaluate_engine_batch" => Ok(evaluate_engine_batch(payload)),
        "filter_fetchable_batch" => Ok(filter_fetchable_batch(payload)),
        "format_pipeline_summary" => Ok(format_pipeline_summary(payload)),
        "select_deepen_candidates" => Ok(select_deepen_candidates(payload)),
        "classify_search_response" => Ok(classify_search_response(payload)),
        "classify_browser_serp_outcome" => Ok(classify_browser_serp_outcome(payload)),
        "detect_proxy_urls" => Ok(detect_proxy_urls(payload)),
        "normalize_site_search_results" => Ok(normalize_site_search_results(payload)),
        "xhs_builtin_extractor_js" => Ok(j_str(XHS_CARD_EXTRACT_JS)),
        "xhs_analyze_outcome" => Ok(xhs_analyze_outcome(payload)),
        "searxng_merge_candidates" => Ok(searxng_merge_candidates(payload)),
        "gateway_normalize_byok_results" => gateway_normalize_byok_results(payload),
        "attach_similar_snippets_plan" => Ok(attach_similar_snippets_plan(payload)),
        "accumulate_batch_step" => Ok(accumulate_batch_step(payload)),
        "rank_candidates_full" => Ok(rank_candidates_full(payload)),
        "vertical_detect" => {
            let kind = payload.get_str("kind").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            match query_plan::detect_vertical_by_type(kind, query) {
                None => Ok(JsonValue::Null),
                Some(v) => Ok(JsonValue::Object(vec![
                    ("type".into(), j_str(v.kind)),
                    ("identifier".into(), j_str(v.identifier)),
                    (
                        "params".into(),
                        JsonValue::Object(
                            v.params
                                .into_iter()
                                .map(|(k, val)| (k, j_str(val)))
                                .collect(),
                        ),
                    ),
                ])),
            }
        }
        "vertical_domain_meta" => Ok(vertical_domain_meta()),
        "vertical_describe_domains" => Ok(vertical_describe_domains(payload)),
        "vertical_structured_items" => Ok(vertical_structured_items(payload)),
        "vertical_plan_news_rss" => Ok(vertical_plan_news_rss(
            payload.get_str("query").unwrap_or(""),
        )),
        "vertical_format_openalex_academic" => Ok(vertical_format_openalex_academic(payload)),
        "vertical_format_code_free_text" => Ok(vertical_format_code_free_text(payload)),
        "vertical_travel_meta" => Ok(vertical_travel_meta(payload.get_str("kind").unwrap_or(""))),
        "vertical_build_travel_args" => Ok(vertical_build_travel_args(payload)),
        "mcp_tool_metadata" => Ok(mcp_tool_metadata()),
        "format_mcp_vertical_miss" => Ok(j_str(format_mcp_vertical_miss(payload))),
        "reject_multiprocess_msg" => Ok(j_str(reject_multiprocess_msg(
            payload.get_i64("workers").unwrap_or(2),
        ))),
        "parse_config_env" => parse_config_env(payload),
        "extract_arxiv_id_inline" => {
            let text = payload.get_str("text").unwrap_or("");
            Ok(find_inline_arxiv_id(text).map_or(JsonValue::Null, JsonValue::Str))
        }
        other => Err(format!("unknown search_ops action: {other}")),
    }
}

fn find_inline_arxiv_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i + 9 <= n {
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if prev_ok
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && bytes[i + 4] == b'.'
            && bytes[i + 5..i + 9].iter().all(u8::is_ascii_digit)
        {
            let mut end = i + 9;
            if end < n && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let next_ok = end == n || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
            if next_ok {
                return Some(text[i..end].to_string());
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_search_response_challenge_status_results_and_empty() {
        // Challenge form -> soft block
        let challenge = JsonValue::Object(vec![
            ("status_code".into(), j_int(200)),
            ("parsed_count".into(), j_int(0)),
            (
                "body".into(),
                j_str("<html><body><form id=\"challenge-form\"></form></body></html>"),
            ),
        ]);
        assert_eq!(
            classify_search_response(&challenge).get_str("kind"),
            Some("soft")
        );

        // Cloudflare cf-mitigated: challenge header -> soft block even with parsed_count > 0
        let cf = JsonValue::Object(vec![
            ("status_code".into(), j_int(200)),
            ("cf_mitigated".into(), j_str("Challenge")),
            ("parsed_count".into(), j_int(3)),
            ("body".into(), j_str("<html>ok</html>")),
        ]);
        assert_eq!(classify_search_response(&cf).get_str("kind"), Some("soft"));

        // Non-200 HTTP status -> status error with exact code
        let rate_limited = JsonValue::Object(vec![
            ("status_code".into(), j_int(429)),
            ("parsed_count".into(), j_int(0)),
            ("body".into(), j_str("Too Many Requests")),
        ]);
        let rl_res = classify_search_response(&rate_limited);
        assert_eq!(rl_res.get_str("kind"), Some("status"));
        assert_eq!(rl_res.get_i64("value"), Some(429));

        // 200 with parsed rows -> results
        let ok = JsonValue::Object(vec![
            ("status_code".into(), j_int(200)),
            ("parsed_count".into(), j_int(5)),
            ("body".into(), j_str("<html>results</html>")),
        ]);
        let ok_res = classify_search_response(&ok);
        assert_eq!(ok_res.get_str("kind"), Some("results"));
        assert_eq!(ok_res.get_i64("value"), Some(5));

        // 200 with 0 parsed rows and large body (> 20KB) -> soft block; small clean body -> empty
        let large_zero = JsonValue::Object(vec![
            ("status_code".into(), j_int(200)),
            ("parsed_count".into(), j_int(0)),
            ("body".into(), j_str("a".repeat(SOFT_BLOCK_BODY_BYTES + 1))),
        ]);
        assert_eq!(
            classify_search_response(&large_zero).get_str("kind"),
            Some("soft")
        );

        let small_zero = JsonValue::Object(vec![
            ("status_code".into(), j_int(200)),
            ("parsed_count".into(), j_int(0)),
            ("body".into(), j_str("<html>No results</html>")),
        ]);
        assert_eq!(
            classify_search_response(&small_zero).get_str("kind"),
            Some("empty")
        );

        // Browser SERP policy refusal aborts cleanly
        let browser_refused = classify_browser_serp_outcome(&JsonValue::Object(vec![
            ("structured".into(), j_bool(true)),
            ("reason".into(), j_str("policy_unavailable")),
            ("has_html".into(), j_bool(true)),
        ]));
        assert_eq!(browser_refused.get_str("action"), Some("abort"));
        assert_eq!(browser_refused.get_str("log_kind"), Some("policy_refused"));
    }

    #[test]
    fn test_idna_edge_cases_request_validation_and_diversification() {
        // Punycode conversion preserves port, path, query, fragment; strips trailing dot
        assert_eq!(
            idna_ascii_url("https://bücher.de.:8443/search?q=1#top").as_deref(),
            Some("https://xn--bcher-kva.de:8443/search?q=1#top")
        );
        // Empty or invalid host returns None
        assert_eq!(idna_ascii_url("https:///only-path"), None);
        assert_eq!(idna_ascii_url("http://[::1/bad"), None);

        let labels = host_brand_labels_with_idna("https://bücher.de/x");
        assert!(labels.iter().any(|l| l.starts_with("xn--")));
        assert_eq!(
            classify_authority_with_idna("https://bücher.de/x", ""),
            "neutral"
        );

        // Entity diversification spreads across distinct named hosts including IDNA URLs
        let urls = vec![
            "https://bücher.de/a".to_string(),
            "https://bücher.de/b".to_string(),
            "https://example.org/c".to_string(),
        ];
        let scores = vec![0.95, 0.90, 0.80];
        let div = diversify_by_entity_with_idna("bücher vs example", &scores, &urls, 2);
        if let Some(ranks) = div {
            assert_eq!(ranks.len(), 2);
            assert!(ranks.contains(&0));
        }

        // Request validation rejects oversized queries and strips unknown freshness
        let ok_req = validate_search_request(&JsonValue::Object(vec![
            ("query".into(), j_str("rust async")),
            ("freshness".into(), j_str("decade")),
        ]));
        assert_eq!(ok_req.get_bool("ok"), Some(true));
        assert_eq!(ok_req.get_str("freshness"), Some(""));
        assert_eq!(ok_req.get_bool("unknown_freshness"), Some(true));

        let long_req = validate_search_request(&JsonValue::Object(vec![(
            "query".into(),
            j_str("x".repeat(MAX_QUERY_CHARS + 5)),
        )]));
        assert_eq!(long_req.get_bool("ok"), Some(false));
        assert_eq!(long_req.get_str("reason"), Some("query_too_long"));

        // Skip-domain batch evaluation counts blocked domains accurately
        let batch = evaluate_engine_batch(&JsonValue::Object(vec![
            ("query".into(), j_str("rust tokio")),
            ("skip_domains".into(), j_str_vec(&["spam.example".into()])),
            (
                "rows".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![
                        ("url".into(), j_str("https://spam.example/ad")),
                        ("title".into(), j_str("Spam")),
                        ("snippet".into(), j_str("Ad")),
                    ]),
                    JsonValue::Object(vec![
                        ("url".into(), j_str("https://tokio.rs/")),
                        ("title".into(), j_str("Tokio Rust")),
                        ("snippet".into(), j_str("Async runtime for Rust")),
                    ]),
                ]),
            ),
        ]));
        assert_eq!(batch.get_i64("blocked"), Some(1));
        assert_eq!(batch.get("unrelated"), Some(&JsonValue::Null));
    }

    #[test]
    fn test_parse_config_env_casts_explicit_keys_and_invalid_values() {
        let p = JsonValue::Object(vec![
            (
                "env".into(),
                JsonValue::Object(vec![
                    ("FETCH_TOP_N".into(), j_str("12")),
                    ("TOFU_SEARCH_PROXY_RACE".into(), j_str("false")),
                    ("TOFU_SEARCH_GATEWAY_SOURCES".into(), j_str("a, b c")),
                ]),
            ),
            ("explicit_keys".into(), JsonValue::Array(Vec::new())),
        ]);
        let res = parse_config_env(&p).expect("env parse");
        assert_eq!(res.get_i64("fetch_top_n"), Some(12));
        assert_eq!(res.get_bool("proxy_race"), Some(false));
        assert_eq!(
            json_str_list(res.get("gateway_sources")),
            vec!["a", "b", "c"]
        );

        // Explicit keys prevent env from overriding caller-supplied config values
        let p_explicit = JsonValue::Object(vec![
            (
                "env".into(),
                JsonValue::Object(vec![("FETCH_TOP_N".into(), j_str("99"))]),
            ),
            ("explicit_keys".into(), j_str_vec(&["fetch_top_n".into()])),
        ]);
        let res_exp = parse_config_env(&p_explicit).expect("explicit skip");
        assert_eq!(res_exp.get("fetch_top_n"), None);

        // Invalid integer env value is rejected cleanly
        let p_bad_int = JsonValue::Object(vec![
            (
                "env".into(),
                JsonValue::Object(vec![("FETCH_TOP_N".into(), j_str("not_a_number"))]),
            ),
            ("explicit_keys".into(), JsonValue::Array(Vec::new())),
        ]);
        let err = parse_config_env(&p_bad_int).unwrap_err();
        assert!(
            err.contains("FETCH_TOP_N") || err.to_lowercase().contains("int"),
            "unexpected env cast error: {err}"
        );

        assert_eq!(
            dispatch_search_ops(&JsonValue::Object(vec![("action".into(), j_str("nope"))]))
                .unwrap_err(),
            "unknown search_ops action: nope"
        );
    }
}
