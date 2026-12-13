//! Standalone pure-Rust search-core facade and JSON-RPC operation dispatcher.
//!
//! Designed so Rust hosts (`tofu-core-rs`, `tofu-front-host`) and the
//! `tofu-search-cli` binary can consume the full pure-compute search, ranking,
//! fusion, formatting, HTML extraction, citation, and vertical-parser pipeline
//! without linking CPython (`--no-default-features`).

use std::collections::{BTreeMap, HashSet};

pub use crate::authority;
pub use crate::bm25;
pub use crate::citations;
pub use crate::dedup;
pub use crate::formatting::{
    self, author_surnames, evaluate_arxiv_response, evaluate_crossref_title_response,
    evaluate_doi_response, evaluate_s2_title_response, format_search_for_tool_response,
    normalize_title, summarize_verdicts, title_similarity, EngineErrorFact, FormatOptions,
    SearchDiagnostics, UnverifiedCandidate, VerificationSummary, VerificationVerdict,
};
pub use crate::fusion::{
    self, attach_similar_snippets, authority_boost, authority_label,
    dedup_candidates_by_full_content, fuse_and_rank_batches, group_candidates_by_content,
    rank_candidate_indices, rank_candidates, CandidateAccumulator, FusePipelineOptions,
    FusePipelineOutput, SearchCandidate, SimilarSnippet,
};
pub use crate::html;
#[cfg(feature = "http-runtime")]
pub use crate::http_fetch::{
    self, EndpointOverrides, FetchOptions, FetchPageResult, RuntimeConfig, SearchRequest,
    SearchResponse, SearchRuntime,
};
pub use crate::json_lite::{self, JsonValue};
pub use crate::lexical;
#[cfg(feature = "http-runtime")]
pub use crate::mcp_server;
pub use crate::passages;
pub use crate::providers_api;
pub use crate::quality::{
    self, classify_relevance, fetched_body, harvest_links, is_established_evidence,
    partition_fetchable, query_identifiers, score_deepen_candidate, should_fetch_result,
    unrelated_serp_evidence, RelevanceEvidence, RowFields, SourceEvidence, UnrelatedSerpEvidence,
};
pub use crate::query_plan::{
    self, arxiv_build_query, arxiv_sanitize_terms, bing_accept_language, bing_market_for_query,
    detect_vertical_intent, has_web_operators, is_cjk_query, looks_like_flight, looks_like_hotel,
    matches_site_constraints, plan_domain_subtypes, plan_query, site_scopes, QueryPlan, SiteScope,
    VerticalIntent, VerticalPlan, MAX_QUERY_CHARS,
};
pub use crate::readability::{
    self, decode_html_bytes, extract_html_publish_date, extract_metadata,
    extract_readability_markdown, extract_readable_document, fragment_identifier, needs_rendering,
    parse_bing_html, parse_brave_html, parse_ddg_html, restore_completed_streams,
    select_fragment_from_html, try_extract_code_blob, try_extract_github_blob, ContentQuality,
    PageMetadata, ReadableDocument,
};
pub use crate::rerank;
pub use crate::safety::{
    self, blocked_url, blocklist_entry_error, check_host_safe_sync, fetch_skip_entry,
    host_is_allowlisted, ip_is_blocked, ip_str_is_blocked, is_binary_media_url,
    is_bot_extracted_text, is_bot_protection_html, is_known_spa_domain, is_teredo_address,
    is_teredo_str, is_text_asset_ct, looks_like_login_wall, looks_like_text_asset,
    normalize_code_hosting_url, same_blocklist_entry, url_is_blocked, valid_blocklist_entry,
    DomainCircuitBreaker, FetchRefusal, SafetyPolicy,
};
pub use crate::structured;
pub use crate::urlkey;
pub use crate::vertical_parsers::{
    self, clean_npm_repo_url, decode_bing_redirect_url, format_arxiv_paper_markdown,
    format_hf_papers_markdown, format_semantic_scholar_markdown, parse_arxiv_atom_entries,
    parse_crates_io_crate, parse_crossref_doi, parse_ddg_instant_answer_json, parse_gateway_json,
    parse_github_repo, parse_github_search_repos, parse_hf_papers, parse_ipinfo_json,
    parse_marginalia_json, parse_npm_json, parse_nvd_cve_json, parse_pypi_json, parse_searxng_json,
    parse_semantic_scholar_response, parse_stackoverflow_search, unwrap_ddg_url, ArxivEntry,
    EngineRow, HfPaper, ParsedVerticalRecord, S2Paper, SearxngParsed, VerticalItem,
};

// ═══════════════════════════════════════════════════════
//  JSON helpers for `dispatch_op` / `tofu-search-cli`
// ═══════════════════════════════════════════════════════

fn j_str(s: impl Into<String>) -> JsonValue {
    JsonValue::Str(s.into())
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

fn j_bool(b: bool) -> JsonValue {
    JsonValue::Bool(b)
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

fn source_evidence_to_json(ev: &SourceEvidence) -> JsonValue {
    let mut fields = vec![
        ("status".into(), j_str(&ev.status)),
        ("matched_terms".into(), j_str_vec(&ev.matched_terms)),
        ("query_terms".into(), j_str_vec(&ev.query_terms)),
        ("coverage".into(), j_f64(ev.coverage)),
        ("matched_subjects".into(), j_str_vec(&ev.matched_subjects)),
    ];
    if ev.query_echo_only {
        fields.push(("query_echo_only".into(), j_bool(true)));
    }
    JsonValue::Object(fields)
}

fn relevance_evidence_to_json(ev: &RelevanceEvidence) -> JsonValue {
    let mut fields = vec![
        ("status".into(), j_str(&ev.status)),
        ("query_terms".into(), j_str_vec(&ev.query_terms)),
        ("matched_terms".into(), j_str_vec(&ev.matched_terms)),
        ("coverage".into(), j_f64(ev.coverage)),
        (
            "sources".into(),
            JsonValue::Object(vec![
                ("serp".into(), source_evidence_to_json(&ev.serp)),
                ("body".into(), source_evidence_to_json(&ev.body)),
            ]),
        ),
        ("links".into(), source_evidence_to_json(&ev.links)),
        ("body_present".into(), j_bool(ev.body_present)),
        ("cross_language".into(), j_bool(ev.cross_language)),
    ];
    if !ev.provider.is_empty() || !ev.query.is_empty() {
        fields.push(("provider".into(), j_str(&ev.provider)));
        fields.push(("query".into(), j_str(&ev.query)));
    }
    JsonValue::Object(fields)
}

fn similar_snippet_from_json(v: &JsonValue) -> SimilarSnippet {
    SimilarSnippet {
        url: v.get_str("url").unwrap_or("").to_string(),
        title: v.get_str("title").unwrap_or("").to_string(),
        snippet: v.get_str("snippet").unwrap_or("").to_string(),
        source: v.get_str("source").unwrap_or("").to_string(),
        source_rank: v.get_i64("source_rank").map(|n| n.max(0) as usize),
        relevance: v.get_str("relevance").unwrap_or("").to_string(),
    }
}

fn similar_snippet_to_json(s: &SimilarSnippet) -> JsonValue {
    let mut fields = vec![("url".into(), j_str(&s.url))];
    if !s.title.is_empty() {
        fields.push(("title".into(), j_str(&s.title)));
    }
    if !s.snippet.is_empty() {
        fields.push(("snippet".into(), j_str(&s.snippet)));
    }
    if !s.source.is_empty() {
        fields.push(("source".into(), j_str(&s.source)));
    }
    if let Some(sr) = s.source_rank {
        fields.push(("source_rank".into(), j_usize(sr)));
    }
    if !s.relevance.is_empty() {
        fields.push(("relevance".into(), j_str(&s.relevance)));
    }
    JsonValue::Object(fields)
}

fn candidate_from_json(v: &JsonValue) -> SearchCandidate {
    let similar_snippets = v
        .get_array("similar_snippets")
        .map(|arr| arr.iter().map(similar_snippet_from_json).collect())
        .unwrap_or_default();
    let relevance_evidence = v.get("relevance_evidence").and_then(|ev| {
        ev.as_object()?;
        let query_terms = json_str_list(ev.get("query_terms"));
        let matched_terms = json_str_list(ev.get("matched_terms"));
        let serp_obj = ev.get("sources").and_then(|s| s.get("serp"));
        let body_obj = ev.get("sources").and_then(|s| s.get("body"));
        let parse_src = |o: Option<&JsonValue>| SourceEvidence {
            status: o
                .and_then(|x| x.get_str("status"))
                .unwrap_or("unverified")
                .to_string(),
            matched_terms: json_str_list(o.and_then(|x| x.get("matched_terms"))),
            query_terms: json_str_list(o.and_then(|x| x.get("query_terms"))),
            coverage: o.and_then(|x| x.get_f64("coverage")).unwrap_or(0.0),
            matched_subjects: json_str_list(o.and_then(|x| x.get("matched_subjects"))),
            query_echo_only: o
                .and_then(|x| x.get_bool("query_echo_only"))
                .unwrap_or(false),
        };
        Some(RelevanceEvidence {
            status: ev.get_str("status").unwrap_or("unverified").to_string(),
            query_terms,
            matched_terms,
            coverage: ev.get_f64("coverage").unwrap_or(0.0),
            serp: parse_src(serp_obj),
            body: parse_src(body_obj),
            links: parse_src(ev.get("links")),
            body_present: ev.get_bool("body_present").unwrap_or(false),
            cross_language: ev.get_bool("cross_language").unwrap_or(false),
            provider: ev.get_str("provider").unwrap_or("").to_string(),
            query: ev.get_str("query").unwrap_or("").to_string(),
        })
    });
    SearchCandidate {
        title: v.get_str("title").unwrap_or("").to_string(),
        snippet: v.get_str("snippet").unwrap_or("").to_string(),
        url: v.get_str("url").unwrap_or("").to_string(),
        source: v.get_str("source").unwrap_or("").to_string(),
        sources: json_str_list(v.get("sources")),
        upstream_engines: json_str_list(v.get("upstream_engines")),
        duplicate_urls: json_str_list(v.get("duplicate_urls")),
        full_content: v.get_str("full_content").unwrap_or("").to_string(),
        published_date: v.get_str("published_date").unwrap_or("").to_string(),
        publish_date: v.get_str("publish_date").unwrap_or("").to_string(),
        modified_date: v.get_str("modified_date").unwrap_or("").to_string(),
        retrieved_at: v.get_str("retrieved_at").unwrap_or("").to_string(),
        fetch_status: v.get_str("fetch_status").unwrap_or("").to_string(),
        engine_count: v.get_i64("engine_count").map_or(0, |n| n.max(0) as usize),
        rrf_score: v.get_f64("rrf_score").unwrap_or(0.0),
        source_rank: v.get_i64("source_rank").map(|n| n.max(0) as usize),
        relevance: v.get_str("relevance").unwrap_or("").to_string(),
        relevance_evidence,
        similar_snippets,
        similar_snippets_omitted: v
            .get_i64("similar_snippets_omitted")
            .map_or(0, |n| n.max(0) as usize),
    }
}

fn candidate_to_json(c: &SearchCandidate) -> JsonValue {
    let mut fields = vec![
        ("title".into(), j_str(&c.title)),
        ("snippet".into(), j_str(&c.snippet)),
        ("url".into(), j_str(&c.url)),
        ("source".into(), j_str(&c.source)),
    ];
    if !c.sources.is_empty() {
        fields.push(("sources".into(), j_str_vec(&c.sources)));
    }
    if !c.upstream_engines.is_empty() {
        fields.push(("upstream_engines".into(), j_str_vec(&c.upstream_engines)));
    }
    if !c.duplicate_urls.is_empty() {
        fields.push(("duplicate_urls".into(), j_str_vec(&c.duplicate_urls)));
    }
    if !c.full_content.is_empty() {
        fields.push(("full_content".into(), j_str(&c.full_content)));
    }
    if !c.published_date.is_empty() {
        fields.push(("published_date".into(), j_str(&c.published_date)));
    }
    if !c.publish_date.is_empty() {
        fields.push(("publish_date".into(), j_str(&c.publish_date)));
    }
    if !c.modified_date.is_empty() {
        fields.push(("modified_date".into(), j_str(&c.modified_date)));
    }
    if !c.retrieved_at.is_empty() {
        fields.push(("retrieved_at".into(), j_str(&c.retrieved_at)));
    }
    if !c.fetch_status.is_empty() {
        fields.push(("fetch_status".into(), j_str(&c.fetch_status)));
    }
    if c.engine_count > 0 {
        fields.push(("engine_count".into(), j_usize(c.engine_count)));
    }
    if c.rrf_score != 0.0 {
        fields.push(("rrf_score".into(), j_f64(c.rrf_score)));
    }
    if let Some(sr) = c.source_rank {
        fields.push(("source_rank".into(), j_usize(sr)));
    }
    if !c.relevance.is_empty() {
        fields.push(("relevance".into(), j_str(&c.relevance)));
    }
    if let Some(ref ev) = c.relevance_evidence {
        fields.push(("relevance_evidence".into(), relevance_evidence_to_json(ev)));
    }
    if !c.similar_snippets.is_empty() {
        fields.push((
            "similar_snippets".into(),
            JsonValue::Array(
                c.similar_snippets
                    .iter()
                    .map(similar_snippet_to_json)
                    .collect(),
            ),
        ));
    }
    if c.similar_snippets_omitted > 0 {
        fields.push((
            "similar_snippets_omitted".into(),
            j_usize(c.similar_snippets_omitted),
        ));
    }
    JsonValue::Object(fields)
}

fn diagnostics_from_json(v: &JsonValue) -> SearchDiagnostics {
    let mut diag = SearchDiagnostics {
        reason: v.get_str("reason").unwrap_or("").to_string(),
        reason_detail: v.get_str("reason_detail").unwrap_or("").to_string(),
        engine_ok: json_str_list(v.get("engine_ok")),
        engine_empty: json_str_list(v.get("engine_empty")),
        constraint_rejected: v
            .get_i64("constraint_rejected")
            .map_or(0, |n| n.max(0) as usize),
        weak_match_count: v
            .get_i64("weak_match_count")
            .map_or(0, |n| n.max(0) as usize),
        fallback_attempts: json_str_list(v.get("fallback_attempts")),
        unverified_count: v
            .get_i64("unverified_count")
            .map_or(0, |n| n.max(0) as usize),
        deadline_hit: v.get_bool("deadline_hit").unwrap_or(false),
        ..Default::default()
    };
    if let Some(pairs) = v.get_object("engine_errors") {
        for (k, val) in pairs {
            diag.engine_errors
                .insert(k.clone(), val.as_str().unwrap_or("").to_string());
        }
    }
    if let Some(pairs) = v.get_object("engine_unavailable") {
        for (k, val) in pairs {
            if let Some(s) = val.as_str() {
                diag.engine_unavailable.insert(k.clone(), s.to_string());
            }
        }
    }
    if let Some(pairs) = v.get_object("engine_error_facts") {
        for (k, val) in pairs {
            let fact = match val.get_str("kind") {
                Some("timeout") => EngineErrorFact::Timeout,
                Some("http_status") => {
                    if let Some(st) = val.get_i64("status") {
                        if (100..=599).contains(&st) {
                            EngineErrorFact::HttpStatus(st as u16)
                        } else {
                            EngineErrorFact::Error
                        }
                    } else {
                        EngineErrorFact::Error
                    }
                }
                _ => EngineErrorFact::Error,
            };
            diag.engine_error_facts.insert(k.clone(), fact);
        }
    }
    if let Some(pairs) = v.get_object("engine_warnings") {
        for (k, val) in pairs {
            diag.engine_warnings
                .insert(k.clone(), json_str_list(Some(val)));
        }
    }
    if let Some(arr) = v.get_array("unverified_candidates") {
        for item in arr {
            diag.unverified_candidates.push(UnverifiedCandidate {
                url: item.get_str("url").unwrap_or("").to_string(),
                title: item.get_str("title").unwrap_or("").to_string(),
                similar_snippets: item
                    .get_array("similar_snippets")
                    .map(|a| a.iter().map(similar_snippet_from_json).collect())
                    .unwrap_or_default(),
                similar_snippets_omitted: item
                    .get_i64("similar_snippets_omitted")
                    .map_or(0, |n| n.max(0) as usize),
            });
        }
    }
    diag
}

fn citation_from_json(v: &JsonValue) -> citations::Citation {
    citations::Citation {
        key: v.get_str("key").unwrap_or("").to_string(),
        title: v.get_str("title").unwrap_or("").to_string(),
        authors: json_str_list(v.get("authors")),
        year: v.get_str("year").unwrap_or("").to_string(),
        doi: v.get_str("doi").unwrap_or("").to_string(),
        arxiv_id: v.get_str("arxiv_id").unwrap_or("").to_string(),
        entry_type: v.get_str("entry_type").unwrap_or("").to_string(),
        raw: v.get_str("raw").unwrap_or("").to_string(),
    }
}

fn citation_to_json(c: &citations::Citation) -> JsonValue {
    JsonValue::Object(vec![
        ("key".into(), j_str(&c.key)),
        ("title".into(), j_str(&c.title)),
        ("authors".into(), j_str_vec(&c.authors)),
        ("year".into(), j_str(&c.year)),
        ("doi".into(), j_str(&c.doi)),
        ("arxiv_id".into(), j_str(&c.arxiv_id)),
        ("entry_type".into(), j_str(&c.entry_type)),
        ("raw".into(), j_str(&c.raw)),
    ])
}

fn verdict_to_json(v: &VerificationVerdict) -> JsonValue {
    let mut ev = Vec::new();
    if !v.reason.is_empty() {
        ev.push(("reason".into(), j_str(&v.reason)));
    }
    if let Some(st) = v.http_status {
        ev.push(("http_status".into(), j_int(st as i64)));
    }
    if !v.doi.is_empty() {
        ev.push(("doi".into(), j_str(&v.doi)));
    }
    if !v.arxiv_id.is_empty() {
        ev.push(("arxiv_id".into(), j_str(&v.arxiv_id)));
    }
    if !v.claimed_title.is_empty() {
        ev.push(("claimed_title".into(), j_str(&v.claimed_title)));
    }
    if !v.matched_title.is_empty() {
        ev.push(("matched_title".into(), j_str(&v.matched_title)));
    }
    if !v.matched_doi.is_empty() {
        ev.push(("matched_doi".into(), j_str(&v.matched_doi)));
    }
    if let Some(sim) = v.title_similarity {
        ev.push(("title_similarity".into(), j_f64(sim)));
    }
    if let Some(ao) = v.author_overlap {
        ev.push(("author_overlap".into(), j_bool(ao)));
    }
    if let Some(ym) = v.year_match {
        ev.push(("year_match".into(), j_bool(ym)));
    }
    if !v.checked.is_empty() {
        ev.push(("checked".into(), j_str(&v.checked)));
    }
    if !v.source.is_empty() {
        ev.push(("source".into(), j_str(&v.source)));
    }
    JsonValue::Object(vec![
        ("state".into(), j_str(&v.state)),
        (
            "tier".into(),
            v.tier.map_or(JsonValue::Null, |t| j_int(t as i64)),
        ),
        ("method".into(), j_str(&v.method)),
        ("citation".into(), citation_to_json(&v.citation)),
        ("evidence".into(), JsonValue::Object(ev)),
    ])
}

fn vertical_item_to_json(it: &VerticalItem) -> JsonValue {
    let mut fields = vec![
        ("title".into(), j_str(&it.title)),
        ("snippet".into(), j_str(&it.snippet)),
        ("url".into(), j_str(&it.url)),
        ("type".into(), j_str(&it.item_type)),
        ("source".into(), j_str(&it.source)),
    ];
    if !it.year.is_empty() {
        fields.push(("year".into(), j_str(&it.year)));
    }
    if it.citations > 0 {
        fields.push(("citations".into(), j_int(it.citations)));
    }
    if !it.arxiv_id.is_empty() {
        fields.push(("arxiv_id".into(), j_str(&it.arxiv_id)));
    }
    if it.upvotes > 0 {
        fields.push(("upvotes".into(), j_int(it.upvotes)));
    }
    JsonValue::Object(fields)
}

fn vertical_record_to_json(r: &ParsedVerticalRecord) -> JsonValue {
    let mut fields = vec![
        ("domain".into(), j_str(&r.domain)),
        ("type".into(), j_str(&r.kind)),
        ("identifier".into(), j_str(&r.identifier)),
        ("content".into(), j_str(&r.content)),
        ("source".into(), j_str(&r.source)),
    ];
    if !r.items.is_empty() {
        fields.push((
            "items".into(),
            JsonValue::Array(r.items.iter().map(vertical_item_to_json).collect()),
        ));
    }
    JsonValue::Object(fields)
}

fn engine_row_to_json(r: &EngineRow) -> JsonValue {
    let mut fields = vec![
        ("title".into(), j_str(&r.title)),
        ("snippet".into(), j_str(&r.snippet)),
        ("url".into(), j_str(&r.url)),
        ("source".into(), j_str(&r.source)),
    ];
    if !r.full_content.is_empty() {
        fields.push(("full_content".into(), j_str(&r.full_content)));
    }
    if !r.published_date.is_empty() {
        fields.push(("published_date".into(), j_str(&r.published_date)));
    }
    if !r.upstream_engines.is_empty() {
        fields.push(("upstream_engines".into(), j_str_vec(&r.upstream_engines)));
    }
    if r.engine_count > 0 {
        fields.push(("engine_count".into(), j_usize(r.engine_count)));
    }
    JsonValue::Object(fields)
}

fn params_to_json(params: &[(String, String)]) -> JsonValue {
    JsonValue::Object(params.iter().map(|(k, v)| (k.clone(), j_str(v))).collect())
}

fn intent_to_json(v: &VerticalIntent) -> JsonValue {
    JsonValue::Object(vec![
        ("type".into(), j_str(&v.kind)),
        ("domain".into(), j_str(&v.domain)),
        ("identifier".into(), j_str(&v.identifier)),
        ("params".into(), params_to_json(&v.params)),
    ])
}

/// Dispatch one pure-Rust search-pipeline JSON operation (`query-plan`/`plan`,
/// `quality`, `fuse-rank`/`fuse`, `format-results`/`format`, `parse-vertical`,
/// `parse-provider`, `extract-html`/`extract`, `citations`, `safety`, `lexical`,
/// `authority`, `dedup`, `rerank`).
pub fn dispatch_op(op: &str, payload: &JsonValue) -> Result<JsonValue, String> {
    match op {
        "query-plan" | "plan" => dispatch_query_plan(payload),
        "quality" => dispatch_quality(payload),
        "fuse-rank" | "fuse" => dispatch_fuse_rank(payload),
        "format-results" | "format" => dispatch_format_results(payload),
        "parse-vertical" => dispatch_parse_vertical(payload),
        "parse-provider" => dispatch_parse_provider(payload),
        "extract-html" | "extract" => dispatch_extract_html(payload),
        "citations" => dispatch_citations(payload),
        "safety" => dispatch_safety(payload),
        "lexical" => dispatch_lexical(payload),
        "authority" => dispatch_authority(payload),
        "dedup" => dispatch_dedup(payload),
        "rerank" => dispatch_rerank(payload),
        "travel" => dispatch_travel(payload),
        "readers" => dispatch_readers(payload),
        "engine-ops" | "engine_ops" => dispatch_engine_ops(payload),
        "fetch-ops" | "fetch_ops" => crate::fetch_ops::dispatch_fetch_ops(payload),
        "search-ops" | "search_ops" => crate::search_ops::dispatch_search_ops(payload),
        "host-search" | "host_search" => dispatch_host_search(payload),
        other => Err(format!("unknown operation: {other}")),
    }
}

/// Returns true if `op` requires the async HTTP runtime (`search`, `fetch`, `vertical`, `verify`).
pub fn is_async_op(op: &str) -> bool {
    matches!(op, "search" | "fetch" | "vertical" | "verify")
}

/// Dispatch an async HTTP search/fetch/vertical/citation-verification operation.
#[cfg(feature = "http-runtime")]
pub async fn dispatch_async_op(
    op: &str,
    payload: &JsonValue,
    default_runtime: &SearchRuntime,
) -> Result<JsonValue, String> {
    let custom_rt = build_runtime_override(payload)?;
    let rt = custom_rt.as_ref().unwrap_or(default_runtime);
    match op {
        "fetch" => dispatch_async_fetch(payload, rt).await,
        "search" => dispatch_async_search(payload, rt).await,
        "vertical" => dispatch_async_vertical(payload, rt).await,
        "verify" => dispatch_async_verify(payload, rt).await,
        other => dispatch_op(other, payload),
    }
}

fn dispatch_query_plan(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("plan");
    match action {
        "plan" => {
            let query = payload.get_str("query").unwrap_or("");
            let language = payload.get_str("language").unwrap_or("");
            let plan = plan_query(query, language);
            let mut fields = vec![
                ("raw_query".into(), j_str(&plan.raw_query)),
                ("trimmed_query".into(), j_str(&plan.trimmed_query)),
                ("subject".into(), j_str(&plan.subject)),
                ("subject_terms".into(), j_str_vec(&plan.subject_terms)),
                (
                    "site_scopes".into(),
                    JsonValue::Array(
                        plan.site_scopes
                            .iter()
                            .map(|s| {
                                JsonValue::Object(vec![
                                    ("excluded".into(), j_bool(s.excluded)),
                                    ("scope".into(), j_str(&s.scope)),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("has_web_operators".into(), j_bool(plan.has_web_operators)),
                ("exceeds_max_chars".into(), j_bool(plan.exceeds_max_chars)),
                ("is_cjk".into(), j_bool(plan.is_cjk)),
                ("script_families".into(), j_str_vec(&plan.script_families)),
                ("bing_market".into(), j_str(&plan.bing_market)),
                ("bing_setlang".into(), j_str(&plan.bing_setlang)),
                (
                    "bing_accept_language".into(),
                    j_str(bing_accept_language(&plan.bing_market, &plan.bing_setlang)),
                ),
                (
                    "vertical_intent".into(),
                    plan.vertical_intent
                        .as_ref()
                        .map_or(JsonValue::Null, intent_to_json),
                ),
                ("travel_flight_cue".into(), j_bool(plan.travel_flight_cue)),
                ("travel_hotel_cue".into(), j_bool(plan.travel_hotel_cue)),
                ("inferred_category".into(), j_str(&plan.inferred_category)),
            ];
            if let Some(domain) = payload.get_str("domain").filter(|d| !d.is_empty()) {
                let subtypes = plan_domain_subtypes(domain, query);
                fields.push((
                    "domain_plans".into(),
                    JsonValue::Array(
                        subtypes
                            .iter()
                            .map(|p| {
                                JsonValue::Object(vec![
                                    ("type".into(), j_str(&p.kind)),
                                    ("identifier".into(), j_str(&p.identifier)),
                                    ("params".into(), params_to_json(&p.params)),
                                ])
                            })
                            .collect(),
                    ),
                ));
            }
            Ok(JsonValue::Object(fields))
        }
        "arxiv_build_query" => {
            let identity = json_str_list(payload.get("identity_terms"));
            let domain = json_str_list(payload.get("domain_terms"));
            let field = payload.get_str("field").unwrap_or("ti");
            let (q, mode) = arxiv_build_query(&identity, &domain, field);
            Ok(JsonValue::Object(vec![
                ("query".into(), j_str(q)),
                ("mode".into(), j_str(mode)),
            ]))
        }
        "arxiv_sanitize_terms" => {
            let terms = json_str_list(payload.get("terms"));
            Ok(j_str_vec(&arxiv_sanitize_terms(&terms)))
        }
        "bing_market" => {
            let query = payload.get_str("query").unwrap_or("");
            let language = payload.get_str("language").unwrap_or("");
            let (mkt, setlang) = bing_market_for_query(query, language);
            Ok(JsonValue::Object(vec![
                ("mkt".into(), j_str(mkt)),
                ("setlang".into(), j_str(setlang)),
                (
                    "accept_language".into(),
                    j_str(bing_accept_language(mkt, setlang)),
                ),
            ]))
        }
        "domain_subtypes" => {
            let domain = payload.get_str("domain").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            let subtypes = plan_domain_subtypes(domain, query);
            Ok(JsonValue::Array(
                subtypes
                    .iter()
                    .map(|p| {
                        JsonValue::Object(vec![
                            ("type".into(), j_str(&p.kind)),
                            ("identifier".into(), j_str(&p.identifier)),
                            ("params".into(), params_to_json(&p.params)),
                        ])
                    })
                    .collect(),
            ))
        }
        other => Err(format!("unknown query-plan action: {other}")),
    }
}

fn dispatch_quality(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("classify");
    match action {
        "classify" => {
            let query = payload.get_str("query").unwrap_or("");
            let row = payload.get("result").unwrap_or(payload);
            let rf = RowFields {
                title: row.get_str("title").unwrap_or(""),
                snippet: row.get_str("snippet").unwrap_or(""),
                url: row.get_str("url").unwrap_or(""),
                full_content: row.get_str("full_content").unwrap_or(""),
                source: row.get_str("source").unwrap_or(""),
            };
            let ev = classify_relevance(&rf, query);
            let established =
                is_established_evidence(&ev.status, query, rf.full_content, ev.cross_language);
            let mut obj = match relevance_evidence_to_json(&ev) {
                JsonValue::Object(pairs) => pairs,
                _ => Vec::new(),
            };
            obj.push(("is_established".into(), j_bool(established)));
            Ok(JsonValue::Object(obj))
        }
        "unrelated_serp" => {
            let query = payload.get_str("query").unwrap_or("");
            let rows_arr = payload.get_array("results").unwrap_or(&[]);
            let rows: Vec<RowFields<'_>> = rows_arr
                .iter()
                .map(|r| RowFields {
                    title: r.get_str("title").unwrap_or(""),
                    snippet: r.get_str("snippet").unwrap_or(""),
                    url: r.get_str("url").unwrap_or(""),
                    full_content: r.get_str("full_content").unwrap_or(""),
                    source: r.get_str("source").unwrap_or(""),
                })
                .collect();
            match unrelated_serp_evidence(query, &rows) {
                None => Ok(JsonValue::Null),
                Some(ev) => Ok(JsonValue::Object(vec![
                    ("reason".into(), j_str(ev.reason)),
                    ("query".into(), j_str(ev.query)),
                    ("identifiers".into(), j_str_vec(&ev.identifiers)),
                    ("result_count".into(), j_usize(ev.result_count)),
                    ("titles".into(), j_str_vec(&ev.titles)),
                ])),
            }
        }
        "partition_fetchable" => {
            let query = payload.get_str("query").unwrap_or("");
            let min_query_terms = payload.get_i64("min_query_terms").unwrap_or(2).max(0) as usize;
            let min_fetch = payload.get_i64("min_fetch").unwrap_or(3).max(0) as usize;
            let rows: Vec<(String, String)> = payload
                .get_array("results")
                .unwrap_or(&[])
                .iter()
                .map(|r| {
                    (
                        r.get_str("title").unwrap_or("").to_string(),
                        r.get_str("snippet").unwrap_or("").to_string(),
                    )
                })
                .collect();
            let (fetch, skip) = partition_fetchable(query, &rows, min_query_terms, min_fetch);
            Ok(JsonValue::Object(vec![
                (
                    "to_fetch".into(),
                    JsonValue::Array(fetch.into_iter().map(j_usize).collect()),
                ),
                (
                    "skipped".into(),
                    JsonValue::Array(skip.into_iter().map(j_usize).collect()),
                ),
            ]))
        }
        "site_scopes" => {
            let query = payload.get_str("query").unwrap_or("");
            let scopes = site_scopes(query);
            Ok(JsonValue::Array(
                scopes
                    .into_iter()
                    .map(|s| {
                        JsonValue::Object(vec![
                            ("excluded".into(), j_bool(s.excluded)),
                            ("scope".into(), j_str(s.scope)),
                        ])
                    })
                    .collect(),
            ))
        }
        "matches_site_constraints" => {
            let url = payload.get_str("url").unwrap_or("");
            let scopes = if let Some(arr) = payload.get_array("scopes") {
                arr.iter()
                    .map(|s| SiteScope {
                        excluded: s.get_bool("excluded").unwrap_or(false),
                        scope: s.get_str("scope").unwrap_or("").to_string(),
                    })
                    .collect()
            } else {
                let query = payload.get_str("query").unwrap_or("");
                site_scopes(query)
            };
            Ok(j_bool(matches_site_constraints(url, &scopes)))
        }
        "query_identifiers" => {
            let query = payload.get_str("query").unwrap_or("");
            Ok(j_str_vec(&query_identifiers(query)))
        }
        "harvest_and_score_deepen" => {
            let query = payload.get_str("query").unwrap_or("");
            let rows_arr = payload.get_array("results").unwrap_or(&[]);
            let tuples: Vec<(&str, &str, &str)> = rows_arr
                .iter()
                .map(|r| {
                    (
                        r.get_str("url").unwrap_or(""),
                        r.get_str("relevance").unwrap_or(""),
                        r.get_str("full_content").unwrap_or(""),
                    )
                })
                .collect();
            let links = harvest_links(&tuples);
            let q_terms: HashSet<String> = lexical::subject_terms(query);
            Ok(JsonValue::Array(
                links
                    .into_iter()
                    .map(|l| {
                        let score = score_deepen_candidate(&q_terms, &l.anchor, &l.url);
                        JsonValue::Object(vec![
                            ("url".into(), j_str(l.url)),
                            ("anchor".into(), j_str(l.anchor)),
                            ("parent".into(), j_str(l.parent)),
                            ("score".into(), j_f64(score)),
                        ])
                    })
                    .collect(),
            ))
        }
        "score_deepen_candidate" => {
            let q_terms: HashSet<String> = json_str_list(payload.get("query_terms"))
                .into_iter()
                .collect();
            let anchor = payload.get_str("anchor").unwrap_or("");
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_f64(score_deepen_candidate(&q_terms, anchor, url)))
        }
        "should_fetch_result" => {
            let q_terms: HashSet<String> = json_str_list(payload.get("query_terms"))
                .into_iter()
                .collect();
            let title = payload.get_str("title").unwrap_or("");
            let snippet = payload.get_str("snippet").unwrap_or("");
            Ok(j_bool(should_fetch_result(title, snippet, &q_terms)))
        }
        "is_established_evidence" => {
            let status = payload.get_str("status").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            let full_content = payload.get_str("full_content").unwrap_or_else(|| {
                if payload.get_bool("has_full_content").unwrap_or(false) {
                    " "
                } else {
                    ""
                }
            });
            let cross_language = payload.get_bool("cross_language").unwrap_or(false);
            Ok(j_bool(is_established_evidence(
                status,
                query,
                full_content,
                cross_language,
            )))
        }
        other => Err(format!("unknown quality action: {other}")),
    }
}

fn dispatch_fuse_rank(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("fuse_and_rank");
    match action {
        "rank_candidates" => {
            let query = payload.get_str("query").unwrap_or("");
            let top_k = payload.get_i64("top_k").unwrap_or(6).max(0) as usize;
            let candidates: Vec<SearchCandidate> = payload
                .get_array("results")
                .unwrap_or(&[])
                .iter()
                .map(candidate_from_json)
                .collect();
            let sem: Option<Vec<f64>> = payload
                .get_array("semantic_scores")
                .map(|arr| arr.iter().map(|v| v.as_f64().unwrap_or(f64::NAN)).collect());
            let indices = rank_candidate_indices(query, &candidates, top_k, sem.as_deref())?;
            let selected: Vec<JsonValue> = indices
                .iter()
                .map(|&idx| candidate_to_json(&candidates[idx]))
                .collect();
            Ok(JsonValue::Object(vec![
                (
                    "indices".into(),
                    JsonValue::Array(indices.into_iter().map(j_usize).collect()),
                ),
                ("results".into(), JsonValue::Array(selected)),
            ]))
        }
        "accumulate" => {
            let query = payload.get_str("query").unwrap_or("");
            let fetch_pages = payload.get_bool("fetch_pages").unwrap_or(true);
            let max_chars = payload.get_i64("max_chars").unwrap_or(20_000).max(0) as usize;
            let scopes = site_scopes(query);
            let mut acc = CandidateAccumulator::new(query, scopes, fetch_pages, max_chars);
            for batch_val in payload.get_array("batches").unwrap_or(&[]) {
                let tag = batch_val.get_str("engine").unwrap_or("");
                let rows: Vec<SearchCandidate> = batch_val
                    .get_array("rows")
                    .unwrap_or(&[])
                    .iter()
                    .map(candidate_from_json)
                    .collect();
                acc.add_batch(rows, tag);
            }
            Ok(JsonValue::Object(vec![
                (
                    "unique_results".into(),
                    JsonValue::Array(acc.unique_results.iter().map(candidate_to_json).collect()),
                ),
                (
                    "constraint_rejected".into(),
                    j_usize(acc.constraint_rejected),
                ),
                ("all_count".into(), j_usize(acc.all_results.len())),
            ]))
        }
        "fuse_and_rank" => {
            let query = payload.get_str("query").unwrap_or("");
            let opts = FusePipelineOptions {
                max_results: payload.get_i64("max_results").unwrap_or(6).max(0) as usize,
                fetch_pages: payload.get_bool("fetch_pages").unwrap_or(true),
                max_chars: payload.get_i64("max_chars").unwrap_or(20_000).max(0) as usize,
                snippet_dedup_threshold: payload.get_f64("snippet_dedup_threshold").unwrap_or(0.45),
                full_content_dedup_threshold: payload
                    .get_f64("full_content_dedup_threshold")
                    .unwrap_or(0.78),
                rerank: payload.get_bool("rerank").unwrap_or(true),
            };
            let mut batches = Vec::new();
            for batch_val in payload.get_array("batches").unwrap_or(&[]) {
                let tag = batch_val.get_str("engine").unwrap_or("").to_string();
                let rows: Vec<SearchCandidate> = batch_val
                    .get_array("rows")
                    .unwrap_or(&[])
                    .iter()
                    .map(candidate_from_json)
                    .collect();
                batches.push((tag, rows));
            }
            let out = fuse_and_rank_batches(query, batches, &opts)?;
            Ok(JsonValue::Object(vec![
                (
                    "results".into(),
                    JsonValue::Array(out.results.iter().map(candidate_to_json).collect()),
                ),
                (
                    "unverified".into(),
                    JsonValue::Array(out.unverified.iter().map(candidate_to_json).collect()),
                ),
                (
                    "constraint_rejected".into(),
                    j_usize(out.constraint_rejected),
                ),
                ("total_unique".into(), j_usize(out.total_unique)),
            ]))
        }
        "dedup_full_content" => {
            let threshold = payload.get_f64("threshold").unwrap_or(0.78);
            let rows: Vec<SearchCandidate> = payload
                .get_array("results")
                .unwrap_or(&[])
                .iter()
                .map(candidate_from_json)
                .collect();
            let kept = dedup_candidates_by_full_content(rows, threshold);
            Ok(JsonValue::Array(
                kept.iter().map(candidate_to_json).collect(),
            ))
        }
        "canonical_url_key" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_str(urlkey::canonical_url_key(url)))
        }
        other => Err(format!("unknown fuse-rank action: {other}")),
    }
}

fn dispatch_format_results(payload: &JsonValue) -> Result<JsonValue, String> {
    let query = payload.get_str("query").unwrap_or("");
    let results: Vec<SearchCandidate> = payload
        .get_array("results")
        .unwrap_or(&[])
        .iter()
        .map(candidate_from_json)
        .collect();
    let diag = payload
        .get("search_diag")
        .filter(|v| v.as_object().is_some())
        .map(diagnostics_from_json);
    let opts = FormatOptions {
        max_chars_per_result: payload
            .get_i64("max_chars_per_result")
            .map(|n| n.max(0) as usize),
        max_total_content_chars: payload
            .get_i64("max_total_content_chars")
            .map(|n| n.max(0) as usize),
        fetch_tool_name: payload
            .get_str("fetch_tool_name")
            .unwrap_or("fetch_url")
            .to_string(),
    };
    let text = format_search_for_tool_response(&results, diag.as_ref(), query, &opts);
    Ok(j_str(text))
}

fn dispatch_parse_vertical(payload: &JsonValue) -> Result<JsonValue, String> {
    let kind = payload
        .get_str("kind")
        .ok_or_else(|| "parse-vertical requires 'kind'".to_string())?;
    let body = payload.get_str("body").unwrap_or("");
    let max_results = payload.get_i64("max_results").unwrap_or(15).max(0) as usize;
    match kind {
        "arxiv" => {
            let entries = parse_arxiv_atom_entries(body)?;
            Ok(JsonValue::Array(
                entries
                    .into_iter()
                    .map(|e| {
                        JsonValue::Object(vec![
                            ("arxiv_id".into(), j_str(e.arxiv_id)),
                            ("title".into(), j_str(e.title)),
                            ("authors".into(), j_str_vec(&e.authors)),
                            ("summary".into(), j_str(e.summary)),
                            ("published".into(), j_str(e.published)),
                            ("primary_category".into(), j_str(e.primary_category)),
                            ("categories".into(), j_str_vec(&e.categories)),
                            ("pdf_url".into(), j_str(e.pdf_url)),
                            ("abs_url".into(), j_str(e.abs_url)),
                        ])
                    })
                    .collect(),
            ))
        }
        "arxiv_markdown" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let entries = parse_arxiv_atom_entries(body)?;
            let Some(first) = entries.first() else {
                return Ok(JsonValue::Null);
            };
            Ok(j_str(format_arxiv_paper_markdown(first, identifier)))
        }
        "semantic_scholar" => {
            let mode = payload.get_str("mode").unwrap_or("related");
            let target = payload.get_str("target").unwrap_or("");
            let papers = parse_semantic_scholar_response(body, mode, max_results)?;
            let md = format_semantic_scholar_markdown(target, mode, &papers);
            Ok(JsonValue::Object(vec![
                ("content".into(), j_str(md)),
                (
                    "papers".into(),
                    JsonValue::Array(
                        papers
                            .into_iter()
                            .map(|p| {
                                JsonValue::Object(vec![
                                    ("title".into(), j_str(p.title)),
                                    ("year".into(), j_str(p.year)),
                                    ("citations".into(), j_int(p.citations)),
                                    ("arxiv_id".into(), j_str(p.arxiv_id)),
                                    ("url".into(), j_str(p.url)),
                                    ("snippet".into(), j_str(p.snippet)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]))
        }
        "openalex" => {
            let works = structured::parse_openalex_works(body, max_results);
            Ok(JsonValue::Array(
                works
                    .into_iter()
                    .map(|w| {
                        JsonValue::Object(vec![
                            ("id".into(), j_str(w.id)),
                            ("title".into(), j_str(w.title)),
                            ("year".into(), j_str(w.year)),
                            ("citations".into(), j_int(w.citations)),
                            ("doi".into(), j_str(w.doi)),
                            ("arxiv_id".into(), j_str(w.arxiv_id)),
                            ("url".into(), j_str(w.url)),
                            ("pdf_url".into(), j_str(w.pdf_url)),
                            ("authors".into(), j_str_vec(&w.authors)),
                            ("venue".into(), j_str(w.venue)),
                            ("abstract_text".into(), j_str(w.abstract_text)),
                        ])
                    })
                    .collect(),
            ))
        }
        "openalex_format" => {
            Ok(structured::format_openalex_work(body).map_or(JsonValue::Null, JsonValue::Str))
        }
        "openalex_abstract" => Ok(j_str(structured::reconstruct_openalex_abstract(body))),
        "github_repo" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let readme = payload.get_str("readme");
            let rec = parse_github_repo(body, identifier, readme)?;
            Ok(vertical_record_to_json(&rec))
        }
        "github_search" => {
            let items = parse_github_search_repos(body, max_results)?;
            Ok(JsonValue::Array(
                items.iter().map(vertical_item_to_json).collect(),
            ))
        }
        "crates" => {
            let crate_name = payload.get_str("identifier").unwrap_or("");
            let rec = parse_crates_io_crate(body, crate_name)?;
            Ok(vertical_record_to_json(&rec))
        }
        "stackoverflow_search" => {
            let items = parse_stackoverflow_search(body, max_results)?;
            Ok(JsonValue::Array(
                items.iter().map(vertical_item_to_json).collect(),
            ))
        }
        "hf_papers" => {
            let sort = payload.get_bool("sort_by_upvotes").unwrap_or(false);
            let heading = payload.get_str("heading").unwrap_or("");
            let papers = parse_hf_papers(body, sort, max_results)?;
            let md = format_hf_papers_markdown(heading, &papers);
            Ok(JsonValue::Object(vec![
                ("content".into(), j_str(md)),
                (
                    "papers".into(),
                    JsonValue::Array(
                        papers
                            .into_iter()
                            .map(|p| {
                                JsonValue::Object(vec![
                                    ("id".into(), j_str(p.id)),
                                    ("title".into(), j_str(p.title)),
                                    ("upvotes".into(), j_int(p.upvotes)),
                                    ("summary".into(), j_str(p.summary)),
                                    ("url".into(), j_str(p.url)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]))
        }
        "crossref" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let rec = parse_crossref_doi(body, identifier)?;
            Ok(vertical_record_to_json(&rec))
        }
        "pypi" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let rec = parse_pypi_json(body, identifier)?;
            Ok(vertical_record_to_json(&rec))
        }
        "npm" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let rec = parse_npm_json(body, identifier)?;
            Ok(vertical_record_to_json(&rec))
        }
        "cve" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let rec = parse_nvd_cve_json(body, identifier)?;
            Ok(rec
                .as_ref()
                .map_or(JsonValue::Null, vertical_record_to_json))
        }
        "ipinfo" => {
            let identifier = payload.get_str("identifier").unwrap_or("");
            let rec = parse_ipinfo_json(body, identifier)?;
            Ok(vertical_record_to_json(&rec))
        }
        "rss" => {
            let default_source = payload.get_str("default_source").unwrap_or("RSS");
            let entries = structured::parse_rss_feed(body, default_source, max_results);
            Ok(JsonValue::Array(
                entries
                    .into_iter()
                    .map(|e| {
                        let mut fields = vec![
                            ("title".into(), j_str(e.title)),
                            ("snippet".into(), j_str(e.snippet)),
                            ("url".into(), j_str(e.url)),
                            ("source".into(), j_str(e.source)),
                        ];
                        if !e.published_date.is_empty() {
                            fields.push(("published_date".into(), j_str(e.published_date)));
                        }
                        JsonValue::Object(fields)
                    })
                    .collect(),
            ))
        }
        "wikipedia" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(structured::format_wikipedia_extract(body, url)
                .map_or(JsonValue::Null, JsonValue::Str))
        }
        "stackexchange_qa" => {
            let answers = payload.get_str("answers_json").unwrap_or("");
            Ok(structured::format_stackexchange_qa(body, answers)
                .map_or(JsonValue::Null, JsonValue::Str))
        }
        "hn" => {
            let comments = json_str_list(payload.get("comments_json"));
            Ok(structured::format_hn_thread(body, &comments)
                .map_or(JsonValue::Null, JsonValue::Str))
        }
        "github_item" => {
            let comments = payload.get_str("comments_json").unwrap_or("");
            let item_kind = payload.get_str("item_kind").unwrap_or("issue");
            Ok(structured::format_github_item(body, comments, item_kind)
                .map_or(JsonValue::Null, JsonValue::Str))
        }
        other => Err(format!("unknown vertical kind: {other}")),
    }
}

fn dispatch_parse_provider(payload: &JsonValue) -> Result<JsonValue, String> {
    let provider = payload
        .get_str("provider")
        .ok_or_else(|| "parse-provider requires 'provider'".to_string())?;
    let action = payload.get_str("action").unwrap_or("parse");
    let max_results = payload.get_i64("max_results").unwrap_or(6).max(0) as usize;

    if action == "request" {
        let query = payload.get_str("query").unwrap_or("");
        let freshness = payload.get_str("freshness").unwrap_or("");
        let full_content = payload.get_bool("full_content").unwrap_or(false);
        let api_key = payload.get_str("api_key").unwrap_or("");
        let req = providers_api::build_provider_request(
            provider,
            query,
            max_results,
            freshness,
            full_content,
            api_key,
        )?;
        let hdrs: BTreeMap<String, String> = req.headers.into_iter().collect();
        let params: BTreeMap<String, String> = req.params.into_iter().collect();
        return Ok(JsonValue::Object(vec![
            ("method".into(), j_str(req.method)),
            ("url".into(), j_str(req.url)),
            (
                "headers".into(),
                JsonValue::Object(hdrs.into_iter().map(|(k, v)| (k, j_str(v))).collect()),
            ),
            (
                "params".into(),
                JsonValue::Object(params.into_iter().map(|(k, v)| (k, j_str(v))).collect()),
            ),
            ("body_json".into(), j_str(req.body_json)),
        ]));
    }

    let body = payload.get_str("body").unwrap_or("");
    match provider {
        "tavily" | "brave_api" | "exa" | "serper" | "bocha" => {
            let rows = providers_api::parse_provider_response(provider, body, max_results)?;
            Ok(JsonValue::Array(
                rows.into_iter()
                    .map(|r| {
                        let mut fields = vec![
                            ("title".into(), j_str(r.title)),
                            ("snippet".into(), j_str(r.snippet)),
                            ("url".into(), j_str(r.url)),
                            ("source".into(), j_str(r.source)),
                        ];
                        if !r.full_content.is_empty() {
                            fields.push(("full_content".into(), j_str(r.full_content)));
                        }
                        if !r.published_date.is_empty() {
                            fields.push(("published_date".into(), j_str(r.published_date)));
                        }
                        JsonValue::Object(fields)
                    })
                    .collect(),
            ))
        }
        "searxng" => {
            let parsed = parse_searxng_json(body, max_results)?;
            Ok(JsonValue::Object(vec![
                (
                    "rows".into(),
                    JsonValue::Array(parsed.rows.iter().map(engine_row_to_json).collect()),
                ),
                ("warnings".into(), j_str_vec(&parsed.warnings)),
            ]))
        }
        "marginalia" => {
            let rows = parse_marginalia_json(body, max_results)?;
            Ok(JsonValue::Array(
                rows.iter().map(engine_row_to_json).collect(),
            ))
        }
        "ddg_api" => {
            let query = payload.get_str("query").unwrap_or("");
            let rows = parse_ddg_instant_answer_json(body, query, max_results)?;
            Ok(JsonValue::Array(
                rows.iter().map(engine_row_to_json).collect(),
            ))
        }
        "gateway" => {
            let source_id = payload.get_str("source_id").unwrap_or("");
            let tag = payload.get_str("tag").unwrap_or("");
            let api_key = payload.get_str("api_key").unwrap_or("");
            let full_content = payload.get_bool("full_content").unwrap_or(false);
            let freshness = payload.get_str("freshness").unwrap_or("");
            let today_iso = payload.get_str("today");
            let parsed = parse_gateway_json(
                body,
                source_id,
                tag,
                api_key,
                full_content,
                freshness,
                today_iso,
            )?;
            match parsed {
                None => Ok(JsonValue::Null),
                Some(rows) => Ok(JsonValue::Array(
                    rows.iter().map(engine_row_to_json).collect(),
                )),
            }
        }
        "decode_bing_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(decode_bing_redirect_url(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "unwrap_ddg_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(unwrap_ddg_url(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "bing_html" => {
            let source = payload.get_str("source").unwrap_or("Bing");
            let rows = parse_bing_html(body, max_results, source);
            Ok(JsonValue::Array(
                rows.iter().map(engine_row_to_json).collect(),
            ))
        }
        "ddg_html" => {
            let source = payload.get_str("source").unwrap_or("DuckDuckGo");
            let cap = payload.get_i64("max_results").map(|n| n.max(0) as usize);
            let rows = parse_ddg_html(body, cap, source);
            Ok(JsonValue::Array(
                rows.iter().map(engine_row_to_json).collect(),
            ))
        }
        "brave_html" => {
            let rows = parse_brave_html(body, max_results);
            Ok(JsonValue::Array(
                rows.iter().map(engine_row_to_json).collect(),
            ))
        }
        other => Err(format!("unknown provider: {other}")),
    }
}

fn dispatch_extract_html(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("extract_document");
    match action {
        "extract_document" => {
            let html_text = payload.get_str("html").unwrap_or("");
            let main_text = payload.get_str("main_text");
            let url = payload.get_str("url").unwrap_or("");
            let max_chars = payload.get_i64("max_chars");
            let want_rendering = payload.get_bool("want_rendering").unwrap_or(false);
            let out = html::extract::extract_document(
                html_text,
                main_text,
                url,
                max_chars,
                want_rendering,
            );
            let rendering = out.rendering.map_or(JsonValue::Null, |sig| {
                JsonValue::Object(vec![
                    ("application_root".into(), j_bool(sig.application_root)),
                    ("primary_region".into(), j_bool(sig.primary_region)),
                    ("readable_primary".into(), j_bool(sig.readable_primary)),
                    (
                        "requires_javascript".into(),
                        j_bool(sig.requires_javascript),
                    ),
                ])
            });
            Ok(JsonValue::Object(vec![
                (
                    "text".into(),
                    out.text.map_or(JsonValue::Null, JsonValue::Str),
                ),
                ("rendering".into(), rendering),
            ]))
        }
        "extract_readable" => {
            let html_text = payload.get_str("html").unwrap_or("");
            let url = payload.get_str("url").unwrap_or("");
            let max_chars = payload.get_i64("max_chars");
            let want_rendering = payload.get_bool("want_rendering").unwrap_or(true);
            let doc = extract_readable_document(html_text, url, max_chars, want_rendering);
            let rendering = doc.rendering.map_or(JsonValue::Null, |sig| {
                JsonValue::Object(vec![
                    ("application_root".into(), j_bool(sig.application_root)),
                    ("primary_region".into(), j_bool(sig.primary_region)),
                    ("readable_primary".into(), j_bool(sig.readable_primary)),
                    (
                        "requires_javascript".into(),
                        j_bool(sig.requires_javascript),
                    ),
                ])
            });
            Ok(JsonValue::Object(vec![
                (
                    "text".into(),
                    doc.text.map_or(JsonValue::Null, JsonValue::Str),
                ),
                (
                    "metadata".into(),
                    JsonValue::Object(vec![
                        ("title".into(), j_str(doc.metadata.title)),
                        ("description".into(), j_str(doc.metadata.description)),
                        ("canonical_url".into(), j_str(doc.metadata.canonical_url)),
                        ("author".into(), j_str(doc.metadata.author)),
                        ("publish_date".into(), j_str(doc.metadata.publish_date)),
                    ]),
                ),
                (
                    "quality".into(),
                    JsonValue::Object(vec![
                        ("char_count".into(), j_usize(doc.quality.char_count)),
                        ("word_count".into(), j_usize(doc.quality.word_count)),
                        ("link_density".into(), j_f64(doc.quality.link_density)),
                        (
                            "text_to_html_ratio".into(),
                            j_f64(doc.quality.text_to_html_ratio),
                        ),
                        ("score".into(), j_f64(doc.quality.score)),
                        (
                            "is_bot_challenge".into(),
                            j_bool(doc.quality.is_bot_challenge),
                        ),
                        ("is_login_wall".into(), j_bool(doc.quality.is_login_wall)),
                        (
                            "needs_js_rendering".into(),
                            j_bool(doc.quality.needs_js_rendering),
                        ),
                    ]),
                ),
                ("rendering".into(), rendering),
                (
                    "fragment_matched".into(),
                    doc.fragment_matched.map_or(JsonValue::Null, JsonValue::Str),
                ),
            ]))
        }
        "extract_publish_date" => {
            let html_text = payload.get_str("html").unwrap_or("");
            Ok(j_str(extract_html_publish_date(html_text)))
        }
        "extract_code_blob" => {
            let html_text = payload.get_str("html").unwrap_or("");
            let url = payload.get_str("url").unwrap_or("");
            Ok(try_extract_code_blob(html_text, url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "extract_github_blob" => {
            let html_text = payload.get_str("html").unwrap_or("");
            Ok(try_extract_github_blob(html_text).map_or(JsonValue::Null, JsonValue::Str))
        }
        "restore_streams" => {
            let html_text = payload.get_str("html").unwrap_or("");
            Ok(j_str(restore_completed_streams(html_text)))
        }
        "fragment_identifier" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(fragment_identifier(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "select_fragment" => {
            let html_text = payload.get_str("html").unwrap_or("");
            let id = payload.get_str("identifier").unwrap_or("");
            let (scoped, doc_text) = select_fragment_from_html(html_text, id);
            Ok(JsonValue::Object(vec![
                (
                    "html".into(),
                    scoped.map_or(JsonValue::Null, JsonValue::Str),
                ),
                ("document_text".into(), j_str(doc_text)),
            ]))
        }
        "needs_rendering" => {
            let html_len = payload.get_i64("html_length").unwrap_or(0).max(0) as usize;
            let text = payload.get_str("extracted_text").unwrap_or("");
            let sig = payload.get("signals").and_then(|s| {
                s.as_object()?;
                Some(html::extract::Rendering {
                    application_root: s.get_bool("application_root").unwrap_or(false),
                    primary_region: s.get_bool("primary_region").unwrap_or(false),
                    readable_primary: s.get_bool("readable_primary").unwrap_or(false),
                    requires_javascript: s.get_bool("requires_javascript").unwrap_or(false),
                })
            });
            Ok(j_bool(needs_rendering(html_len, text, sig)))
        }
        "html_fragment_to_text" => {
            let html_text = payload.get_str("html").unwrap_or("");
            Ok(j_str(structured::html_fragment_to_text(html_text)))
        }
        "select_passages" => {
            let text = payload.get_str("text").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            let max_chars = payload.get_i64("max_chars").unwrap_or(1_200);
            let chunk_chars = payload.get_i64("chunk_chars").unwrap_or(1_200);
            let include_lead = payload.get_bool("include_lead").unwrap_or(false);
            let fallback_edges = payload.get_bool("fallback_edges").unwrap_or(false);
            Ok(j_str(passages::select_relevant_passages(
                text,
                query,
                max_chars,
                chunk_chars,
                include_lead,
                fallback_edges,
            )))
        }
        "decode_bytes" => {
            let b64 = payload.get_str("raw_b64").unwrap_or("");
            let raw = readability::decode_base64_std(b64)?;
            let hint = payload.get_str("hint").filter(|s| !s.is_empty());
            let (text, _enc) = decode_html_bytes(&raw, hint);
            Ok(j_str(text))
        }
        other => Err(format!("unknown extract-html action: {other}")),
    }
}

fn dispatch_citations(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("parse_bibtex");
    match action {
        "parse_bibtex" => {
            let text = payload.get_str("text").unwrap_or("");
            let cits = citations::parse_bibtex(text);
            Ok(JsonValue::Array(
                cits.iter().map(citation_to_json).collect(),
            ))
        }
        "parse_references" => {
            let text = payload.get_str("text").unwrap_or("");
            let cits = citations::parse_references(text);
            Ok(JsonValue::Array(
                cits.iter().map(citation_to_json).collect(),
            ))
        }
        "extract_citations" => {
            let text = payload.get_str("text").unwrap_or("");
            let cits = citations::extract_citations_from_text(text);
            Ok(JsonValue::Array(
                cits.iter().map(citation_to_json).collect(),
            ))
        }
        "extract_identifiers" => {
            let raw = payload.get_str("text").unwrap_or("");
            let (doi, arxiv_id) = citations::extract_identifiers(raw);
            Ok(JsonValue::Object(vec![
                ("doi".into(), j_str(doi)),
                ("arxiv_id".into(), j_str(arxiv_id)),
            ]))
        }
        "title_similarity" => {
            let a = payload.get_str("a").unwrap_or("");
            let b = payload.get_str("b").unwrap_or("");
            Ok(j_f64(title_similarity(a, b)))
        }
        "normalize_title" => {
            let t = payload.get_str("title").unwrap_or("");
            Ok(j_str(normalize_title(t)))
        }
        "author_surnames" => {
            let authors = json_str_list(payload.get("authors"));
            let mut names: Vec<String> = author_surnames(&authors).into_iter().collect();
            names.sort();
            Ok(j_str_vec(&names))
        }
        "verify_doi" => {
            let cit = citation_from_json(payload.get("citation").unwrap_or(payload));
            let status = payload.get_i64("status").unwrap_or(200).clamp(0, 999) as u16;
            let body = payload.get_str("body").unwrap_or("");
            Ok(verdict_to_json(&evaluate_doi_response(&cit, status, body)))
        }
        "verify_arxiv" => {
            let cit = citation_from_json(payload.get("citation").unwrap_or(payload));
            let status = payload.get_i64("status").unwrap_or(200).clamp(0, 999) as u16;
            let body = payload.get_str("body").unwrap_or("");
            Ok(verdict_to_json(&evaluate_arxiv_response(
                &cit, status, body,
            )))
        }
        "verify_crossref_title" => {
            let cit = citation_from_json(payload.get("citation").unwrap_or(payload));
            let status = payload.get_i64("status").unwrap_or(200).clamp(0, 999) as u16;
            let body = payload.get_str("body").unwrap_or("");
            Ok(verdict_to_json(&evaluate_crossref_title_response(
                &cit, status, body,
            )))
        }
        "verify_s2_title" => {
            let cit = citation_from_json(payload.get("citation").unwrap_or(payload));
            let status = payload.get_i64("status").unwrap_or(200).clamp(0, 999) as u16;
            let body = payload.get_str("body").unwrap_or("");
            Ok(evaluate_s2_title_response(&cit, status, body)
                .as_ref()
                .map_or(JsonValue::Null, verdict_to_json))
        }
        "summarize" => {
            let verdicts_arr = payload.get_array("verdicts").unwrap_or(&[]);
            let mut verified = 0usize;
            let mut suspicious = 0usize;
            let mut unverifiable = 0usize;
            let mut sus_vals = Vec::new();
            for item in verdicts_arr {
                match item.get_str("state").unwrap_or("") {
                    formatting::VERIFIED => verified += 1,
                    formatting::SUSPICIOUS => {
                        suspicious += 1;
                        sus_vals.push(item.clone());
                    }
                    _ => unverifiable += 1,
                }
            }
            Ok(JsonValue::Object(vec![
                ("total".into(), j_usize(verdicts_arr.len())),
                (
                    "counts".into(),
                    JsonValue::Object(vec![
                        ("verified".into(), j_usize(verified)),
                        ("suspicious".into(), j_usize(suspicious)),
                        ("unverifiable".into(), j_usize(unverifiable)),
                    ]),
                ),
                ("suspicious".into(), JsonValue::Array(sus_vals)),
                ("has_suspicious".into(), j_bool(suspicious > 0)),
            ]))
        }
        other => Err(format!("unknown citations action: {other}")),
    }
}

fn dispatch_safety(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("blocked_url");
    match action {
        "blocked_url" => {
            let url = payload.get_str("url").unwrap_or("");
            let entries = json_str_list(payload.get("entries"));
            Ok(blocked_url(url, &entries).map_or(JsonValue::Null, JsonValue::Str))
        }
        "url_is_blocked" => {
            let url = payload.get_str("url").unwrap_or("");
            let entries = json_str_list(payload.get("entries"));
            Ok(j_bool(url_is_blocked(url, &entries)))
        }
        "valid_blocklist_entry" => {
            let entry = payload.get_str("entry").unwrap_or("");
            Ok(j_bool(valid_blocklist_entry(entry)))
        }
        "blocklist_entry_error" => {
            let entry = payload.get_str("entry").unwrap_or("");
            Ok(blocklist_entry_error(entry).map_or(JsonValue::Null, JsonValue::Str))
        }
        "same_blocklist_entry" => {
            let first = payload.get_str("first").unwrap_or("");
            let second = payload.get_str("second").unwrap_or("");
            Ok(j_bool(same_blocklist_entry(first, second)))
        }
        "ip_is_blocked" => {
            let ip = payload.get_str("ip").unwrap_or("");
            Ok(j_bool(ip_str_is_blocked(ip)))
        }
        "is_teredo" => {
            let ip = payload.get_str("ip").unwrap_or("");
            Ok(j_bool(is_teredo_str(ip)))
        }
        "host_is_allowlisted" => {
            let host = payload.get_str("host").unwrap_or("");
            let allow = json_str_list(payload.get("allow_private_hosts"));
            Ok(j_bool(host_is_allowlisted(host, &allow)))
        }
        "check_host_safe" => {
            let host = payload.get_str("host").unwrap_or("");
            let allow = json_str_list(payload.get("allow_private_hosts"));
            Ok(j_bool(check_host_safe_sync(host, &allow)))
        }
        "fetch_skip_entry" => {
            let url = payload.get_str("url").unwrap_or("");
            let extra = json_str_list(payload.get("extra_skip"));
            Ok(fetch_skip_entry(url, &extra).map_or(JsonValue::Null, JsonValue::Str))
        }
        "is_text_asset_ct" => {
            let ct = payload.get_str("content_type").unwrap_or("");
            Ok(j_bool(is_text_asset_ct(ct)))
        }
        "looks_like_text_asset" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_bool(looks_like_text_asset(url)))
        }
        "is_binary_media_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_bool(is_binary_media_url(url)))
        }
        "is_known_spa_domain" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_bool(is_known_spa_domain(url)))
        }
        "normalize_code_hosting_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_str(normalize_code_hosting_url(url)))
        }
        "is_bot_protection_html" => {
            let html = payload.get_str("html").unwrap_or("");
            Ok(j_bool(is_bot_protection_html(html)))
        }
        "is_bot_extracted_text" => {
            let text = payload.get_str("text").unwrap_or("");
            Ok(j_bool(is_bot_extracted_text(text)))
        }
        "looks_like_login_wall" => {
            let text = payload.get_str("text").unwrap_or("");
            Ok(j_bool(looks_like_login_wall(text)))
        }
        other => Err(format!("unknown safety action: {other}")),
    }
}

fn dispatch_lexical(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("tokenize");
    let text = payload.get_str("text").unwrap_or("");
    match action {
        "tokenize" => Ok(j_str_vec(&lexical::tokenize(text))),
        "matching_text" => Ok(j_str(lexical::matching_text(text))),
        "query_subject" => Ok(j_str(lexical::query_subject(text))),
        "subject_terms" => {
            let mut terms: Vec<String> = lexical::subject_terms(text).into_iter().collect();
            terms.sort();
            Ok(j_str_vec(&terms))
        }
        other => Err(format!("unknown lexical action: {other}")),
    }
}

fn dispatch_authority(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("classify_authority");
    match action {
        "brand_tokens" => {
            let text = payload.get_str("text").unwrap_or("");
            let tokens: Vec<String> = authority::brand_tokens(text).into_iter().collect();
            Ok(j_str_vec(&tokens))
        }
        "host_brand_labels" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_str_vec(&crate::search_ops::host_brand_labels_with_idna(
                url,
            )))
        }
        "classify_authority" => {
            let url = payload.get_str("url").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            Ok(j_str(crate::search_ops::classify_authority_with_idna(
                url, query,
            )))
        }
        "authority_label" => {
            let url = payload.get_str("url").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            Ok(j_str(authority_label(url, query)))
        }
        other => Err(format!("unknown authority action: {other}")),
    }
}

fn dispatch_dedup(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("canonical_url_key");
    match action {
        "canonical_url_key" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_str(urlkey::canonical_url_key(url)))
        }
        "text_shingles" => {
            let text = payload.get_str("text").unwrap_or("");
            let mut s: Vec<String> = dedup::text_shingles(text).into_iter().collect();
            s.sort();
            Ok(j_str_vec(&s))
        }
        "full_text_shingles" => {
            let text = payload.get_str("text").unwrap_or("");
            let mut s: Vec<String> = dedup::full_text_shingles(text).into_iter().collect();
            s.sort();
            Ok(j_str_vec(&s))
        }
        "group_indices" => {
            let texts = json_str_list(payload.get("texts"));
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let threshold = payload.get_f64("threshold").unwrap_or(0.45);
            let groups = dedup::group_indices(&refs, threshold);
            Ok(JsonValue::Array(
                groups
                    .into_iter()
                    .map(|g| JsonValue::Array(g.into_iter().map(j_usize).collect()))
                    .collect(),
            ))
        }
        "full_content_duplicates" => {
            let texts = json_str_list(payload.get("texts"));
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let threshold = payload.get_f64("threshold").unwrap_or(0.78);
            let decisions = dedup::full_content_duplicates(&refs, threshold);
            Ok(JsonValue::Array(
                decisions
                    .into_iter()
                    .map(|d| d.map_or(JsonValue::Null, j_usize))
                    .collect(),
            ))
        }
        other => Err(format!("unknown dedup action: {other}")),
    }
}

fn dispatch_rerank(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("bm25_scores");
    match action {
        "bm25_scores" => {
            let query_terms = json_str_list(payload.get("query_terms"));
            let doc_texts = json_str_list(payload.get("doc_texts"));
            let scores = bm25::bm25_scores(&query_terms, &doc_texts);
            Ok(JsonValue::Array(scores.into_iter().map(j_f64).collect()))
        }
        "build_doc_text" => {
            let full = payload.get_str("full_content");
            let title = payload.get_str("title");
            let snippet = payload.get_str("snippet");
            let query = payload.get_str("query").unwrap_or("");
            Ok(j_str(rerank::build_doc_text(full, title, snippet, query)))
        }
        "build_scoring_texts" => {
            let query = payload.get_str("query").unwrap_or("");
            let rows: Vec<(Option<String>, Option<String>, Option<String>)> = payload
                .get_array("rows")
                .unwrap_or(&[])
                .iter()
                .map(|r| {
                    let full = r
                        .get_str("full_content")
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let title = r.get_str("title").map(String::from);
                    let snippet = r.get_str("snippet").map(String::from);
                    (full, title, snippet)
                })
                .collect();
            Ok(j_str_vec(&rerank::build_scoring_texts(query, &rows)))
        }
        "domain_key" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(j_str(rerank::domain_key(url)))
        }
        "diversify_by_domain" => {
            let query = payload.get_str("query").unwrap_or("");
            let scores: Vec<f64> = payload
                .get_array("scores")
                .unwrap_or(&[])
                .iter()
                .map(|v| v.as_f64().unwrap_or(0.0))
                .collect();
            let urls = json_str_list(payload.get("urls"));
            let top_k = payload.get_i64("top_k").unwrap_or(6);
            let max_per_domain = payload.get_i64("max_per_domain").unwrap_or(2);
            let idx = rerank::diversify_by_domain(query, &scores, &urls, top_k, max_per_domain);
            Ok(JsonValue::Array(idx.into_iter().map(j_usize).collect()))
        }
        "diversify_by_entity" => {
            let query = payload.get_str("query").unwrap_or("");
            let scores: Vec<f64> = payload
                .get_array("scores")
                .unwrap_or(&[])
                .iter()
                .map(|v| v.as_f64().unwrap_or(0.0))
                .collect();
            let urls = json_str_list(payload.get("urls"));
            let top_k = payload.get_i64("top_k").unwrap_or(6);
            match crate::search_ops::diversify_by_entity_with_idna(query, &scores, &urls, top_k) {
                None => Ok(JsonValue::Object(vec![
                    ("status".into(), j_str("no_diversify")),
                    ("indices".into(), JsonValue::Null),
                ])),
                Some(ranks) => Ok(JsonValue::Object(vec![
                    ("status".into(), j_str("ranks")),
                    (
                        "indices".into(),
                        JsonValue::Array(ranks.into_iter().map(j_usize).collect()),
                    ),
                ])),
            }
        }
        other => Err(format!("unknown rerank action: {other}")),
    }
}

fn parse_today_or_now(payload: &JsonValue) -> chrono::NaiveDate {
    if let Some(s) = payload.get_str("today").filter(|s| !s.is_empty()) {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            return d;
        }
    }
    chrono::Utc::now().date_naive()
}

fn dispatch_travel(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "looks_like_flight" => {
            let q = payload.get_str("query").unwrap_or("");
            Ok(j_bool(crate::travel::looks_like_flight(q)))
        }
        "looks_like_hotel" => {
            let q = payload.get_str("query").unwrap_or("");
            Ok(j_bool(crate::travel::looks_like_hotel(q)))
        }
        "parse_flight_query" => {
            let q = payload.get_str("query").unwrap_or("");
            let today = parse_today_or_now(payload);
            Ok(match crate::travel::parse_flight_query(q, today) {
                None => JsonValue::Null,
                Some(s) => JsonValue::Object(vec![
                    ("from_text".into(), j_str(s.from_text)),
                    ("to_text".into(), j_str(s.to_text)),
                    ("from_date".into(), j_str(s.from_date)),
                    ("trip_type".into(), j_str(s.trip_type)),
                    ("ret_date".into(), j_str(s.ret_date)),
                    ("adults".into(), j_int(s.adults)),
                    ("children".into(), j_int(s.children)),
                    ("cabin".into(), j_str(s.cabin)),
                    ("notes".into(), j_str_vec(&s.notes)),
                ]),
            })
        }
        "parse_hotel_query" => {
            let q = payload.get_str("query").unwrap_or("");
            let today = parse_today_or_now(payload);
            Ok(match crate::travel::parse_hotel_query(q, today) {
                None => JsonValue::Null,
                Some(s) => JsonValue::Object(vec![
                    ("place".into(), j_str(s.place)),
                    ("check_in_date".into(), j_str(s.check_in_date)),
                    ("place_type".into(), j_str(s.place_type)),
                    ("stay_nights".into(), j_int(s.stay_nights)),
                    (
                        "star_ratings".into(),
                        JsonValue::Array(s.star_ratings.into_iter().map(j_f64).collect()),
                    ),
                    ("origin_query".into(), j_str(s.origin_query)),
                    ("notes".into(), j_str_vec(&s.notes)),
                ]),
            })
        }
        "sign_flyai_headers" => {
            let body_text = payload.get_str("body_text").unwrap_or("");
            let key = payload.get_str("key").unwrap_or("");
            let secret = payload.get_str("secret").unwrap_or("");
            let pathname = payload.get_str("pathname").unwrap_or("/");
            let method = payload.get_str("method").unwrap_or("POST");
            let ts = payload.get_str("ts").unwrap_or("");
            let nonce = payload.get_str("nonce").unwrap_or("");
            let hdrs = crate::travel::sign_flyai_headers(
                body_text, key, secret, pathname, method, ts, nonce,
            );
            Ok(JsonValue::Object(
                hdrs.into_iter().map(|(k, v)| (k, j_str(v))).collect(),
            ))
        }
        "format_flyai_flights" => {
            let empty = JsonValue::Object(Vec::new());
            let slots = payload.get("slots").unwrap_or(&empty);
            let data = payload.get("data").unwrap_or(&empty);
            Ok(crate::travel::format_flyai_flights(slots, data).unwrap_or(JsonValue::Null))
        }
        "format_flyai_hotels" => {
            let empty = JsonValue::Object(Vec::new());
            let slots = payload.get("slots").unwrap_or(&empty);
            let data = payload.get("data").unwrap_or(&empty);
            Ok(crate::travel::format_flyai_hotels(slots, data).unwrap_or(JsonValue::Null))
        }
        "normalize_place" => {
            let text = payload.get_str("text").unwrap_or("");
            Ok(j_str(crate::travel::normalize_place(text)))
        }
        "candidate_matches" => {
            let empty = JsonValue::Object(Vec::new());
            let cand = payload.get("cand").unwrap_or(&empty);
            let place = payload.get_str("place").unwrap_or("");
            Ok(j_bool(crate::travel::candidate_matches(cand, place)))
        }
        "resolve_airport_match" => {
            let empty = JsonValue::Object(Vec::new());
            let data = payload.get("data").unwrap_or(&empty);
            let place = payload.get_str("place").unwrap_or("");
            Ok(match crate::travel::resolve_airport_match(data, place) {
                None => JsonValue::Null,
                Some((city, airport, display)) => {
                    JsonValue::Array(vec![j_str(city), j_str(airport), j_str(display)])
                }
            })
        }
        "format_rollinggo_flights" => {
            let empty = JsonValue::Object(Vec::new());
            let slots = payload.get("slots").unwrap_or(&empty);
            let origin = payload.get_str("origin_name").unwrap_or("");
            let dest = payload.get_str("dest_name").unwrap_or("");
            let data = payload.get("data").unwrap_or(&empty);
            Ok(
                crate::travel::format_rollinggo_flights(slots, origin, dest, data)
                    .unwrap_or(JsonValue::Null),
            )
        }
        "format_rollinggo_hotels" => {
            let empty = JsonValue::Object(Vec::new());
            let slots = payload.get("slots").unwrap_or(&empty);
            let data = payload.get("data").unwrap_or(&empty);
            Ok(crate::travel::format_rollinggo_hotels(slots, data).unwrap_or(JsonValue::Null))
        }
        "parse_sse_frames" => {
            let text = payload.get_str("text").unwrap_or("");
            Ok(crate::travel::parse_sse_frames(text).unwrap_or(JsonValue::Null))
        }
        "unwrap_mcp_tool_result" => {
            let empty = JsonValue::Object(Vec::new());
            let env = payload.get("envelope").unwrap_or(&empty);
            Ok(crate::travel::unwrap_mcp_tool_result(env).unwrap_or(JsonValue::Null))
        }
        "mcp_headers" => {
            let api_key = payload.get_str("api_key").unwrap_or("");
            let session_id = payload.get_str("session_id").unwrap_or("");
            let method = payload.get_str("method").unwrap_or("");
            let name = payload.get_str("name").unwrap_or("");
            let hdrs = crate::travel::mcp_headers(api_key, session_id, method, name);
            Ok(JsonValue::Object(
                hdrs.into_iter().map(|(k, v)| (k, j_str(v))).collect(),
            ))
        }
        other => Err(format!("unknown travel action: {other}")),
    }
}

fn dispatch_readers(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "extract_tweet_id" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(crate::readers::extract_tweet_id(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "js_number_to_string" => {
            let val = payload.get_f64("val").unwrap_or(0.0);
            let radix = payload.get_i64("radix").unwrap_or(36).clamp(2, 36) as u32;
            Ok(j_str(crate::readers::js_number_to_string(val, radix)))
        }
        "syndication_token" => {
            let tid = payload.get_str("tweet_id").unwrap_or("");
            Ok(j_str(crate::readers::syndication_token(tid)))
        }
        "parse_tweet_result" => {
            let empty = JsonValue::Object(Vec::new());
            let data = payload.get("data").unwrap_or(&empty);
            Ok(crate::readers::parse_tweet_result(data).map_or(JsonValue::Null, JsonValue::Str))
        }
        "parse_wikipedia_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(match crate::readers::parse_wikipedia_url(url) {
                None => JsonValue::Null,
                Some((lang, title)) => JsonValue::Array(vec![j_str(lang), j_str(title)]),
            })
        }
        "parse_stackexchange_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(match crate::readers::parse_stackexchange_url(url) {
                None => JsonValue::Null,
                Some((site, qid)) => JsonValue::Array(vec![j_str(site), j_str(qid)]),
            })
        }
        "extract_hn_id" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(crate::readers::extract_hn_id(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "parse_github_api_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(match crate::readers::parse_github_api_url(url) {
                None => JsonValue::Null,
                Some((owner, repo, kind, r)) => {
                    JsonValue::Array(vec![j_str(owner), j_str(repo), j_str(kind), j_str(r)])
                }
            })
        }
        "openalex_paper_api_url" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(crate::readers::openalex_paper_api_url(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "is_text_alternate_type" => {
            let mt = payload.get_str("media_type").unwrap_or("");
            Ok(j_bool(crate::readers::is_text_alternate_type(mt)))
        }
        "declared_text_alternate" => {
            let doc_url = payload.get_str("document_url").unwrap_or("");
            let link_hdr = payload.get_str("link_header").unwrap_or("");
            let html = payload.get_str("html").unwrap_or("");
            Ok(
                crate::readers::declared_text_alternate(doc_url, link_hdr, html)
                    .map_or(JsonValue::Null, JsonValue::Str),
            )
        }
        "fetch_failure_observation" => {
            let cause = payload.get_str("reason");
            let (reason, message, status) = crate::readers::fetch_failure_observation(cause);
            let mut fields = vec![("message".into(), j_str(message))];
            if let Some(r) = reason {
                fields.push(("reason".into(), j_str(r)));
            }
            if let Some(st) = status {
                fields.push(("http_status".into(), j_int(st as i64)));
            }
            Ok(JsonValue::Object(fields))
        }
        "browser_proxy_options" => {
            let value = payload.get_str("value").unwrap_or("");
            crate::readers::browser_proxy_options(value)
        }
        "is_browser_skip_domain" => {
            let url = payload.get_str("url").unwrap_or("");
            Ok(crate::readers::is_browser_skip_domain(url).map_or(JsonValue::Null, JsonValue::Str))
        }
        "build_filter_messages" => {
            let raw_text = payload.get_str("raw_text").unwrap_or("");
            let mode = payload.get_str("mode").unwrap_or("gate");
            let url = payload.get_str("url").unwrap_or("");
            let query = payload.get_str("query").unwrap_or("");
            let user_question = payload.get_str("user_question").unwrap_or("");
            let gate_max = payload
                .get_i64("gate_input_max_chars")
                .unwrap_or(12_000)
                .max(0) as usize;
            let (msgs, sent_chars) = crate::readers::build_filter_messages(
                raw_text,
                mode,
                url,
                query,
                user_question,
                gate_max,
            );
            let msg_arr = msgs
                .into_iter()
                .map(|(role, content)| {
                    JsonValue::Object(vec![
                        ("role".into(), j_str(role)),
                        ("content".into(), j_str(content)),
                    ])
                })
                .collect();
            Ok(JsonValue::Object(vec![
                ("messages".into(), JsonValue::Array(msg_arr)),
                ("sent_chars".into(), j_usize(sent_chars)),
            ]))
        }
        "evaluate_filter_reply" => {
            let mode = payload.get_str("mode").unwrap_or("gate");
            let reply = payload.get_str("reply").unwrap_or("");
            let raw_text = payload.get_str("raw_text").unwrap_or("");
            let (act, output, cache_val) =
                crate::readers::evaluate_filter_reply(mode, reply, raw_text);
            Ok(JsonValue::Object(vec![
                ("action".into(), j_str(act)),
                ("output".into(), j_str(output)),
                (
                    "cache_value".into(),
                    cache_val.map_or(JsonValue::Null, JsonValue::Str),
                ),
            ]))
        }
        "parse_cache_control" => {
            let hdr = payload.get_str("header").unwrap_or("");
            let map = crate::readers::parse_cache_control_directives(hdr);
            Ok(JsonValue::Object(
                map.into_iter()
                    .map(|(k, v)| (k, v.map_or(JsonValue::Null, JsonValue::Str)))
                    .collect(),
            ))
        }
        "valid_head_range" => {
            let r = payload.get_str("range").unwrap_or("");
            let cr = payload.get_str("content_range").unwrap_or("");
            let cl = payload.get_str("content_length").unwrap_or("");
            let wb = payload.get_i64("wire_bytes").unwrap_or(-1);
            Ok(j_bool(crate::readers::valid_head_range(r, cr, cl, wb)))
        }
        "evaluate_http_freshness" => {
            let cc = payload.get_str("cache_control").unwrap_or("");
            let has_sc = payload.get_bool("has_set_cookie").unwrap_or(false);
            let has_vary = payload.get_bool("has_vary").unwrap_or(false);
            let age = payload.get_str("age");
            let date = payload.get_str("date");
            let expires = payload.get_str("expires");
            let received_at = payload.get_f64("received_at").unwrap_or(0.0);
            let (admitted, expiry) = crate::readers::evaluate_http_freshness(
                cc,
                has_sc,
                has_vary,
                age,
                date,
                expires,
                received_at,
            );
            Ok(JsonValue::Object(vec![
                ("admitted".into(), j_bool(admitted)),
                ("expiry".into(), expiry.map_or(JsonValue::Null, j_f64)),
            ]))
        }
        other => Err(format!("unknown readers action: {other}")),
    }
}

fn dispatch_engine_ops(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "clean_text" => Ok(j_str(crate::engine_ops::clean_text(
            payload.get_str("text").unwrap_or(""),
        ))),
        "make_result" => Ok(crate::engine_ops::make_result(
            payload.get_str("title").unwrap_or(""),
            payload.get_str("snippet").unwrap_or(""),
            payload.get_str("url").unwrap_or(""),
            payload.get_str("source").unwrap_or(""),
            payload.get_i64("title_max").unwrap_or(200).max(0) as usize,
            payload.get_i64("snippet_max").unwrap_or(500).max(0) as usize,
        )),
        "stock_detect" => Ok(crate::engine_ops::stock_detect(
            payload.get_str("query").unwrap_or(""),
        )
        .map_or(JsonValue::Null, JsonValue::Str)),
        "parse_yahoo_chart" => {
            let empty = JsonValue::Object(Vec::new());
            let data = payload.get("data").unwrap_or(&empty);
            let ident = payload.get_str("identifier").unwrap_or("");
            Ok(crate::engine_ops::parse_yahoo_chart_json(data, ident).unwrap_or(JsonValue::Null))
        }
        "parse_google_finance_html" => {
            let html = payload.get_str("html").unwrap_or("");
            let ident = payload.get_str("identifier").unwrap_or("");
            Ok(
                crate::engine_ops::parse_google_finance_html(html, ident)
                    .unwrap_or(JsonValue::Null),
            )
        }
        "gateway_cooldown_key" => {
            let (u, h, s) = crate::engine_ops::gateway_cooldown_key(
                payload.get_str("url").unwrap_or(""),
                payload.get_str("api_key").unwrap_or(""),
                payload.get_str("source_id").unwrap_or(""),
            );
            Ok(JsonValue::Array(vec![j_str(u), j_str(h), j_str(s)]))
        }
        "gateway_safe_message" => Ok(j_str(crate::engine_ops::gateway_safe_message(
            payload.get_str("value").unwrap_or(""),
            payload.get_str("api_key").unwrap_or(""),
            payload.get_i64("limit").unwrap_or(160).max(0) as usize,
        ))),
        "gateway_published_date" => Ok(j_str(crate::engine_ops::gateway_published_date(
            payload.get_str("value").unwrap_or(""),
        ))),
        "gateway_source_url" => Ok(j_str(crate::engine_ops::gateway_source_url(
            payload.get_str("url").unwrap_or(""),
        ))),
        "gateway_clean_body" => Ok(j_str(crate::engine_ops::gateway_clean_body(
            payload.get_str("text").unwrap_or(""),
        ))),
        "parse_gateway_payload" => {
            let empty = JsonValue::Object(Vec::new());
            let data = payload.get("payload").unwrap_or(&empty);
            let source_id = payload.get_str("source_id").unwrap_or("");
            let tag = payload.get_str("tag").unwrap_or("");
            let api_key = payload.get_str("api_key").unwrap_or("");
            let full_content = payload.get_bool("full_content").unwrap_or(false);
            let freshness = payload.get_str("freshness").unwrap_or("");
            let today = parse_today_or_now(payload);
            match crate::engine_ops::parse_gateway_payload(
                data,
                source_id,
                tag,
                api_key,
                full_content,
                freshness,
                today,
            ) {
                Ok(Some(rows)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("rate_limited".into(), j_bool(false)),
                    ("results".into(), JsonValue::Array(rows)),
                ])),
                Ok(None) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("rate_limited".into(), j_bool(true)),
                    ("results".into(), JsonValue::Null),
                ])),
                Err(msg) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("error".into(), j_str(msg)),
                ])),
            }
        }
        "searxng_valid_url" => Ok(j_bool(crate::engine_ops::searxng_valid_url(
            payload.get_str("url").unwrap_or(""),
        ))),
        "searxng_is_bot_wall" => Ok(j_bool(crate::engine_ops::searxng_is_bot_wall(
            payload.get_str("html").unwrap_or(""),
        ))),
        "searxng_parse_html" => {
            let html = payload.get_str("html").unwrap_or("");
            let max_r = payload.get_i64("max_results").unwrap_or(6).max(0) as usize;
            Ok(JsonValue::Array(crate::engine_ops::searxng_parse_html(
                html, max_r,
            )))
        }
        "searxng_evaluate_outcome" => {
            let empty = JsonValue::Object(Vec::new());
            let status = payload.get_i64("status").unwrap_or(0);
            let headers = payload.get("headers").unwrap_or(&empty);
            let text = payload.get_str("text").unwrap_or("");
            let max_r = payload.get_i64("max_results").unwrap_or(6).max(0) as usize;
            match crate::engine_ops::searxng_evaluate_outcome(status, headers, text, max_r) {
                Ok((rows, warnings)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("rows".into(), JsonValue::Array(rows)),
                    ("warnings".into(), j_str_vec(&warnings)),
                ])),
                Err(code) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("code".into(), j_str(code)),
                ])),
            }
        }
        "xhs_probed_extractor" => Ok(j_str(crate::engine_ops::xhs_probed_extractor(
            payload.get_str("js").unwrap_or("[]"),
        ))),
        "xhs_normalize_items" => {
            let items = payload.get_array("items").unwrap_or(&[]);
            let max_r = payload.get_i64("max_results").unwrap_or(10).max(0) as usize;
            Ok(JsonValue::Array(crate::engine_ops::xhs_normalize_items(
                items, max_r,
            )))
        }
        "build_proxy_attempt_plan" => {
            let urls = json_str_list(payload.get("urls"));
            let explicit_primary = payload.get_bool("explicit_primary").unwrap_or(false);
            let dual = payload.get_bool("dual").unwrap_or(true);
            let preferred = payload.get_str("preferred");
            let plan = crate::engine_ops::build_proxy_attempt_plan(
                &urls,
                explicit_primary,
                dual,
                preferred,
            );
            Ok(JsonValue::Array(
                plan.into_iter()
                    .map(|(mode, kw)| {
                        JsonValue::Array(vec![j_str(mode), kw.unwrap_or(JsonValue::Null)])
                    })
                    .collect(),
            ))
        }
        "fetch_host_key" => Ok(j_str(crate::engine_ops::fetch_host_key(
            payload.get_str("url").unwrap_or(""),
        ))),
        "plan_engine_selection" => {
            let query = payload.get_str("query").unwrap_or("");
            let requested = payload.get("requested").and_then(|v| {
                if matches!(v, JsonValue::Null) {
                    None
                } else {
                    Some(json_str_list(Some(v)))
                }
            });
            let freshness = payload.get_str("freshness").unwrap_or("");
            let free = json_str_list(payload.get("free_engine_names"));
            let gw = json_str_list(payload.get("gateway_tags"));
            let sites = json_str_list(payload.get("site_tags"));
            let xhs_ok = payload.get_bool("xhs_available").unwrap_or(false);
            let free_policy = payload.get_str("free_policy").unwrap_or("fallback");
            match crate::engine_ops::plan_engine_selection(
                query,
                requested.as_deref(),
                freshness,
                &free,
                &gw,
                &sites,
                xhs_ok,
                free_policy,
            ) {
                Ok((allow, deferred, allow_rec, warn)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("allow".into(), j_str_vec(&allow)),
                    ("deferred".into(), j_str_vec(&deferred)),
                    ("allow_free_recovery".into(), j_bool(allow_rec)),
                    ("unknown_policy_warn".into(), j_bool(warn)),
                ])),
                Err((reason, detail)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("reason".into(), j_str(reason)),
                    ("detail".into(), j_str(detail)),
                ])),
            }
        }
        "build_search_diagnostics" => Ok(crate::engine_ops::build_search_diagnostics(payload)),
        "format_news_rss" => {
            let q = payload.get_str("query").unwrap_or("");
            let rows = payload.get_array("rows").unwrap_or(&[]);
            Ok(crate::engine_ops::format_news_rss_results(q, rows).unwrap_or(JsonValue::Null))
        }
        "format_wikipedia_search" => {
            let q = payload.get_str("query").unwrap_or("");
            let lang = payload.get_str("lang").unwrap_or("en");
            let lead = payload.get_str("lead");
            let hits = payload.get_array("hits").unwrap_or(&[]);
            Ok(
                crate::engine_ops::format_wikipedia_search_results(q, lang, lead, hits)
                    .unwrap_or(JsonValue::Null),
            )
        }
        "merge_vertical_domain_records" => {
            let domain = payload.get_str("domain").unwrap_or("");
            let sources = payload.get_array("sources").unwrap_or(&[]);
            Ok(
                crate::engine_ops::merge_vertical_domain_records(domain, sources)
                    .unwrap_or(JsonValue::Null),
            )
        }
        "format_mcp_vertical_description" => {
            let domains = payload.get_array("domains").unwrap_or(&[]);
            Ok(j_str(crate::engine_ops::format_mcp_vertical_description(
                domains,
            )))
        }
        "format_mcp_fetch_failure_note" => {
            let url = payload.get_str("url").unwrap_or("");
            let cause = payload.get_str("reason");
            Ok(j_str(crate::engine_ops::format_mcp_fetch_failure_note(
                url, cause,
            )))
        }
        "build_engine_breakdown" => {
            let rows = payload.get_array("results").unwrap_or(&[]);
            Ok(crate::engine_ops::build_engine_breakdown(rows))
        }
        other => Err(format!("unknown engine_ops action: {other}")),
    }
}

fn dispatch_host_search(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "saved_skip_domains" => Ok(j_str_vec(&crate::host_search::saved_skip_domains(
            payload.get("search_section"),
        ))),
        "saved_fetch_skip_domains" => Ok(j_str_vec(&crate::host_search::saved_fetch_skip_domains(
            payload.get("search_section"),
        ))),
        "strict_saved_skip_domains" => {
            let empty = JsonValue::Null;
            let settings = payload.get("settings").unwrap_or(&empty);
            match crate::host_search::strict_saved_skip_domains(settings) {
                Ok(entries) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("entries".into(), j_str_vec(&entries)),
                ])),
                Err(msg) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("error".into(), j_str(msg)),
                ])),
            }
        }
        "normalise_domain" => Ok(j_str(crate::host_search::normalise_domain(
            payload.get_str("domain").unwrap_or(""),
        ))),
        "plan_settings_updates" => {
            let empty = JsonValue::Object(Vec::new());
            Ok(crate::host_search::plan_settings_updates(
                payload.get("changes").unwrap_or(&empty),
            ))
        }
        "mutate_skip_domains" => {
            let current = json_str_list(payload.get("current"));
            let to_block = json_str_list(payload.get("to_block"));
            let to_unblock = json_str_list(payload.get("to_unblock"));
            Ok(j_str_vec(&crate::host_search::mutate_skip_domains(
                &current,
                &to_block,
                &to_unblock,
            )))
        }
        "gateway_valid_endpoint" => {
            let val = payload.get_str("value").unwrap_or("");
            crate::host_search::gateway_valid_endpoint(val).map(JsonValue::Str)
        }
        "gateway_normalize_catalog_entry" => {
            let empty = JsonValue::Null;
            let raw = payload.get("raw").unwrap_or(&empty);
            crate::host_search::gateway_normalize_catalog_entry(raw)
        }
        "gateway_prepare_update" => {
            let empty = JsonValue::Null;
            let incoming = payload.get("incoming").unwrap_or(&empty);
            let catalog_ids = json_str_list(payload.get("catalog_ids"));
            match crate::host_search::gateway_prepare_update(incoming, &catalog_ids) {
                Ok((persisted, key)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(true)),
                    ("persisted".into(), persisted),
                    ("api_key".into(), j_str(key)),
                ])),
                Err((msg, field)) => Ok(JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("error".into(), j_str(msg)),
                    (
                        "field".into(),
                        field.map_or(JsonValue::Null, JsonValue::Str),
                    ),
                ])),
            }
        }
        "gateway_public_settings" => {
            let hint = payload.get_str("hint").unwrap_or("");
            Ok(crate::host_search::gateway_public_settings(
                payload.get("saved_search"),
                hint,
            ))
        }
        "gateway_engine_settings" => {
            let ep = payload.get_str("catalog_endpoint");
            let key = payload.get_str("vault_key").unwrap_or("");
            let (settings, inactive_reason) =
                crate::host_search::gateway_engine_settings(payload.get("saved_search"), ep, key);
            Ok(JsonValue::Object(vec![
                ("settings".into(), settings),
                (
                    "inactive_reason".into(),
                    inactive_reason.map_or(JsonValue::Null, JsonValue::Str),
                ),
            ]))
        }
        "project_extraction" => {
            let reply = payload.get_str("reply").unwrap_or("");
            let source = payload.get_str("source").unwrap_or("");
            let excerpt = payload.get_str("excerpt").unwrap_or("");
            let exhaustive = payload.get_bool("exhaustive").unwrap_or(true);
            crate::host_search::project_extraction(reply, source, excerpt, exhaustive)
                .map(JsonValue::Str)
        }
        "find_first_blocked_url" => {
            let text = payload.get_str("text").unwrap_or("");
            let entries = json_str_list(payload.get("entries"));
            Ok(
                match crate::host_search::find_first_blocked_url(text, &entries) {
                    None => JsonValue::Null,
                    Some((u, e)) => JsonValue::Array(vec![j_str(u), j_str(e)]),
                },
            )
        }
        "withheld_browser_reason" => Ok(j_str(crate::host_search::withheld_browser_reason(
            payload.get_str("refusal").unwrap_or(""),
        ))),
        "select_browser_client" => {
            let clients = payload.get_array("clients").unwrap_or(&[]);
            let cid = payload.get_str("client_id").unwrap_or("");
            let req = json_str_list(payload.get("required_capabilities"));
            let (sel_id, sel_prof) = crate::host_search::select_browser_client(clients, cid, &req);
            Ok(JsonValue::Array(vec![j_str(sel_id), j_str(sel_prof)]))
        }
        "is_browser_unrenderable" => Ok(j_bool(crate::host_search::is_browser_unrenderable(
            payload.get_str("url").unwrap_or(""),
        ))),
        "parse_env_csv" => Ok(j_str_vec(&crate::host_search::parse_env_csv(
            payload.get_str("raw").unwrap_or(""),
        ))),
        "extract_450_placeholder" => {
            let msgs = payload.get_array("messages").unwrap_or(&[]);
            let (url, text) = crate::host_search::extract_450_placeholder(msgs);
            Ok(JsonValue::Object(vec![
                ("url".into(), j_str(url)),
                ("text".into(), j_str(text)),
            ]))
        }
        other => Err(format!("unknown host_search action: {other}")),
    }
}

#[cfg(feature = "http-runtime")]
fn build_runtime_override(payload: &JsonValue) -> Result<Option<SearchRuntime>, String> {
    let has_override = payload.get("config").is_some()
        || payload.get("block_private_addresses").is_some()
        || payload.get("skip_domains").is_some()
        || payload.get("allow_private_hosts").is_some()
        || payload.get("proxy_url").is_some()
        || payload.get("searxng_url").is_some()
        || payload.get("endpoints").is_some();
    if !has_override {
        return Ok(None);
    }
    let src = payload.get("config").unwrap_or(payload);
    let mut cfg = RuntimeConfig::from_env();
    if let Some(t) = src.get_i64("timeout_secs") {
        cfg.timeout_secs = t.max(1) as u64;
    }
    if let Some(d) = src.get_i64("search_deadline_secs") {
        cfg.search_deadline_secs = d.max(1) as u64;
    }
    if let Some(b) = src.get_i64("max_bytes") {
        cfg.max_bytes = b.max(1024) as usize;
    }
    if let Some(c) = src.get_i64("max_chars") {
        cfg.max_chars = c.max(0) as usize;
    }
    if let Some(ua) = src.get_str("user_agent") {
        cfg.user_agent = ua.to_string();
    }
    if let Some(p) = src.get_str("proxy_url") {
        cfg.proxy_url = if p.is_empty() {
            None
        } else {
            Some(p.to_string())
        };
    }
    if let Some(v) = src.get_bool("allow_insecure_ssl") {
        cfg.allow_insecure_ssl = v;
    }
    if let Some(v) = src.get_bool("block_private_addresses") {
        cfg.safety.block_private_addresses = v;
    }
    if src.get("skip_domains").is_some() {
        cfg.safety.skip_domains = json_str_list(src.get("skip_domains"));
    }
    if src.get("fetch_skip_domains").is_some() {
        cfg.safety.fetch_skip_domains = json_str_list(src.get("fetch_skip_domains"));
    }
    if src.get("allow_private_hosts").is_some() {
        cfg.safety.allow_private_hosts = json_str_list(src.get("allow_private_hosts"));
    }
    if let Some(v) = src.get_str("searxng_url") {
        cfg.searxng_url = if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        };
    }
    if let Some(v) = src.get_str("language") {
        cfg.language = v.to_string();
    }
    if let Some(ep) = src.get("endpoints") {
        cfg.endpoints.bing_url = ep.get_str("bing_url").map(String::from);
        cfg.endpoints.brave_url = ep.get_str("brave_url").map(String::from);
        cfg.endpoints.ddg_html_url = ep.get_str("ddg_html_url").map(String::from);
        cfg.endpoints.ddg_api_url = ep.get_str("ddg_api_url").map(String::from);
        cfg.endpoints.marginalia_url = ep.get_str("marginalia_url").map(String::from);
        cfg.endpoints.mwmbl_url = ep.get_str("mwmbl_url").map(String::from);
        cfg.endpoints.arxiv_url = ep.get_str("arxiv_url").map(String::from);
        cfg.endpoints.github_api_url = ep.get_str("github_api_url").map(String::from);
        cfg.endpoints.wikipedia_base_url = ep.get_str("wikipedia_base_url").map(String::from);
        cfg.endpoints.hn_algolia_url = ep.get_str("hn_algolia_url").map(String::from);
        cfg.endpoints.pubmed_base_url = ep.get_str("pubmed_base_url").map(String::from);
        cfg.endpoints.crossref_url = ep.get_str("crossref_url").map(String::from);
        cfg.endpoints.s2_url = ep.get_str("s2_url").map(String::from);
        cfg.endpoints.pypi_url = ep.get_str("pypi_url").map(String::from);
        cfg.endpoints.npm_url = ep.get_str("npm_url").map(String::from);
        cfg.endpoints.crates_url = ep.get_str("crates_url").map(String::from);
        cfg.endpoints.nvd_url = ep.get_str("nvd_url").map(String::from);
        cfg.endpoints.ipinfo_url = ep.get_str("ipinfo_url").map(String::from);
        cfg.endpoints.hf_papers_url = ep.get_str("hf_papers_url").map(String::from);
    }
    Ok(Some(SearchRuntime::new(cfg)?))
}

#[cfg(feature = "http-runtime")]
async fn dispatch_async_fetch(
    payload: &JsonValue,
    rt: &SearchRuntime,
) -> Result<JsonValue, String> {
    let url = payload
        .get_str("url")
        .ok_or_else(|| "fetch requires 'url'".to_string())?;
    let opts = FetchOptions {
        max_chars: payload.get_i64("max_chars").unwrap_or(200_000).max(0) as usize,
        query: payload.get_str("query").unwrap_or("").to_string(),
        timeout_secs: payload.get_i64("timeout_secs").map(|n| n.max(1) as u64),
        bypass_cache: payload.get_bool("bypass_cache").unwrap_or(false),
    };
    let res = rt.fetch_page(url, &opts).await;
    let quality = res.quality.map_or(JsonValue::Null, |q| {
        JsonValue::Object(vec![
            ("char_count".into(), j_usize(q.char_count)),
            ("word_count".into(), j_usize(q.word_count)),
            ("score".into(), j_f64(q.score)),
            ("is_bot_challenge".into(), j_bool(q.is_bot_challenge)),
            ("is_login_wall".into(), j_bool(q.is_login_wall)),
            ("needs_js_rendering".into(), j_bool(q.needs_js_rendering)),
        ])
    });
    Ok(JsonValue::Object(vec![
        ("ok".into(), j_bool(res.ok)),
        ("url".into(), j_str(res.url)),
        ("final_url".into(), j_str(res.final_url)),
        (
            "status_code".into(),
            res.status_code.map_or(JsonValue::Null, |s| j_int(s as i64)),
        ),
        ("content_type".into(), j_str(res.content_type)),
        ("charset".into(), j_str(res.charset)),
        ("title".into(), j_str(res.title)),
        ("publish_date".into(), j_str(res.publish_date)),
        (
            "content".into(),
            res.content.map_or(JsonValue::Null, JsonValue::Str),
        ),
        ("quality".into(), quality),
        ("reason".into(), j_str(res.reason)),
        ("detail".into(), j_str(res.detail)),
        ("cached".into(), j_bool(res.cached)),
    ]))
}

#[cfg(feature = "http-runtime")]
async fn dispatch_async_search(
    payload: &JsonValue,
    rt: &SearchRuntime,
) -> Result<JsonValue, String> {
    let query = payload.get_str("query").unwrap_or("").to_string();
    let req = SearchRequest {
        query,
        max_results: payload.get_i64("max_results").unwrap_or(6).clamp(1, 20) as usize,
        freshness: payload.get_str("freshness").unwrap_or("").to_string(),
        fetch_pages: payload.get_bool("fetch_pages").unwrap_or(true),
        content_budget_chars: payload
            .get_i64("content_budget_chars")
            .map(|n| n.max(0) as usize),
        fetch_tool_name: payload
            .get_str("fetch_tool_name")
            .unwrap_or("fetch_page")
            .to_string(),
        engines: json_str_list(payload.get("engines")),
    };
    let resp = rt.web_search(&req).await;
    Ok(JsonValue::Object(vec![
        (
            "results".into(),
            JsonValue::Array(resp.results.iter().map(candidate_to_json).collect()),
        ),
        (
            "diagnostics".into(),
            JsonValue::Object(vec![
                ("reason".into(), j_str(resp.diagnostics.reason)),
                (
                    "reason_detail".into(),
                    j_str(resp.diagnostics.reason_detail),
                ),
                ("engine_ok".into(), j_str_vec(&resp.diagnostics.engine_ok)),
                (
                    "engine_empty".into(),
                    j_str_vec(&resp.diagnostics.engine_empty),
                ),
                (
                    "constraint_rejected".into(),
                    j_usize(resp.diagnostics.constraint_rejected),
                ),
            ]),
        ),
        ("formatted".into(), j_str(resp.formatted)),
    ]))
}

#[cfg(feature = "http-runtime")]
async fn dispatch_async_vertical(
    payload: &JsonValue,
    rt: &SearchRuntime,
) -> Result<JsonValue, String> {
    if let Some(domain) = payload
        .get_str("domain")
        .filter(|d| !d.is_empty() && *d != "auto")
    {
        let query = payload.get_str("query").unwrap_or("");
        return Ok(rt
            .search_vertical_domain(domain, query)
            .await
            .as_ref()
            .map_or(JsonValue::Null, vertical_record_to_json));
    }
    let kind = payload.get_str("kind").unwrap_or("");
    let identifier = payload
        .get_str("identifier")
        .or_else(|| payload.get_str("query"))
        .unwrap_or("");
    let mut params = Vec::new();
    if let Some(pairs) = payload.get_object("params") {
        for (k, v) in pairs {
            if let Some(s) = v.as_str() {
                params.push((k.clone(), s.to_string()));
            }
        }
    }
    let rec = if !kind.is_empty() {
        rt.fetch_vertical(kind, identifier, &params).await?
    } else if let Some(intent) = detect_vertical_intent(identifier) {
        rt.fetch_vertical(&intent.kind, &intent.identifier, &intent.params)
            .await?
    } else {
        None
    };
    Ok(rec
        .as_ref()
        .map_or(JsonValue::Null, vertical_record_to_json))
}

#[cfg(feature = "http-runtime")]
async fn dispatch_async_verify(
    payload: &JsonValue,
    rt: &SearchRuntime,
) -> Result<JsonValue, String> {
    let text = payload.get_str("text").unwrap_or("");
    let format = payload.get_str("format").unwrap_or("auto");
    let (parsed_format, verdicts, summary) = rt.verify_bibliography(text, format).await;
    Ok(JsonValue::Object(vec![
        ("parsed_format".into(), j_str(parsed_format)),
        (
            "summary".into(),
            JsonValue::Object(vec![
                ("total".into(), j_usize(summary.total)),
                (
                    "counts".into(),
                    JsonValue::Object(vec![
                        ("verified".into(), j_usize(summary.verified)),
                        ("suspicious".into(), j_usize(summary.suspicious)),
                        ("unverifiable".into(), j_usize(summary.unverifiable)),
                    ]),
                ),
                ("has_suspicious".into(), j_bool(summary.has_suspicious)),
            ]),
        ),
        (
            "results".into(),
            JsonValue::Array(verdicts.iter().map(verdict_to_json).collect()),
        ),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_op_covers_core_contracts_and_aliases() {
        // query-plan & alias `plan`
        let qp = dispatch_op(
            "query-plan",
            &json_lite::parse(r#"{"query":"arxiv:2301.07041","domain":"academic"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(qp.get_str("inferred_category"), Some("academic"));
        assert_eq!(qp.get_array("domain_plans").unwrap().len(), 2);
        let qp_alias = dispatch_op(
            "plan",
            &json_lite::parse(r#"{"query":"site:rust-lang.org cargo"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(qp_alias.get_bool("has_web_operators"), Some(true));

        // quality
        let qual = dispatch_op(
            "quality",
            &json_lite::parse(
                r#"{"action":"classify","query":"rust tokio","result":{"title":"Tokio Rust","snippet":"Async runtime","url":"https://tokio.rs"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(qual.get_str("status"), Some("lexical_match"));

        // format-results & alias `format`
        let fmt = dispatch_op(
            "format-results",
            &json_lite::parse(
                r#"{"query":"rust tokio","results":[{"title":"Tokio","url":"https://tokio.rs","source":"Bing","snippet":"Async runtime"}]}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(fmt.as_str().unwrap().contains("[1] Tokio"));
        let fmt_alias = dispatch_op(
            "format",
            &json_lite::parse(r#"{"query":"rust","results":[]}"#).unwrap(),
        )
        .unwrap();
        assert!(fmt_alias
            .as_str()
            .unwrap()
            .contains("No search results found"));

        // extract-html & alias `extract`
        let extracted = dispatch_op(
            "extract",
            &json_lite::parse(
                r#"{"action":"extract_readable","html":"<html><head><title>Doc</title></head><body><main><h1>Title</h1><p>Body paragraph with sufficient text.</p></main></body></html>","url":"https://example.com/doc"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(extracted
            .get_str("text")
            .unwrap()
            .contains("Body paragraph with sufficient text."));

        // safety: SSRF private IP blocked, public IP allowed
        let ssrf_priv = dispatch_op(
            "safety",
            &json_lite::parse(r#"{"action":"ip_is_blocked","ip":"169.254.169.254"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(ssrf_priv.as_bool(), Some(true));
        let ssrf_pub = dispatch_op(
            "safety",
            &json_lite::parse(r#"{"action":"ip_is_blocked","ip":"93.184.216.34"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(ssrf_pub.as_bool(), Some(false));

        // authority, lexical, dedup, citations, travel, readers, search-ops, fetch-ops
        let auth = dispatch_op(
            "authority",
            &json_lite::parse(
                r#"{"action":"classify_authority","url":"https://docs.rs/tokio","query":"tokio docs"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(auth.as_str(), Some("query_match"));
        let auth_gov = dispatch_op(
            "authority",
            &json_lite::parse(
                r#"{"action":"classify_authority","url":"https://www.nasa.gov/mission","query":"space"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(auth_gov.as_str(), Some("reference_host"));

        let lex = dispatch_op(
            "lexical",
            &json_lite::parse(r#"{"action":"tokenize","text":"Rust Tokio Async"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(lex.as_array().unwrap().len(), 3);

        let cite = dispatch_op(
            "citations",
            &json_lite::parse(
                r#"{"action":"parse_bibtex","text":"@article{k1, title={Attention}, year={2017}, doi={10.1000/a}}"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(cite.as_array().unwrap().len(), 1);
        assert_eq!(
            cite.as_array().unwrap()[0].get_str("title"),
            Some("Attention")
        );

        let travel_res = dispatch_op(
            "travel",
            &json_lite::parse(r#"{"action":"looks_like_flight","query":"北京到上海机票"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(travel_res.as_bool(), Some(true));

        let reader_res = dispatch_op(
            "readers",
            &json_lite::parse(
                r#"{"action":"extract_hn_id","url":"https://news.ycombinator.com/item?id=9911"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(reader_res.as_str(), Some("9911"));

        let sops = dispatch_op(
            "search-ops",
            &json_lite::parse(
                r#"{"action":"extract_arxiv_id_inline","text":"See paper 2401.12345 for proof"}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sops.as_str(), Some("2401.12345"));

        let fops = dispatch_op(
            "fetch-ops",
            &json_lite::parse(r#"{"action":"preflight_url_check","url":"ftp://example.com/file"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(fops.get_bool("ok"), Some(false));
        assert_eq!(fops.get_str("reason"), Some("bad_scheme"));

        // is_async_op contract
        for async_op in ["search", "fetch", "vertical", "verify"] {
            assert!(is_async_op(async_op), "{async_op} must be async");
        }
        for sync_op in ["query-plan", "quality", "safety", "fetch-ops", "search-ops"] {
            assert!(!is_async_op(sync_op), "{sync_op} must be sync");
        }
    }

    #[test]
    fn dispatch_op_error_matrix_rejects_unknown_ops_and_subactions() {
        let empty = JsonValue::Object(Vec::new());
        assert_eq!(
            dispatch_op("nonexistent-op", &empty).unwrap_err(),
            "unknown operation: nonexistent-op"
        );

        let bad_action = json_lite::parse(r#"{"action":"bogus_action"}"#).unwrap();
        for (op, expected_prefix) in [
            ("query-plan", "unknown query-plan action: bogus_action"),
            ("quality", "unknown quality action: bogus_action"),
            ("fuse-rank", "unknown fuse-rank action: bogus_action"),
            ("extract-html", "unknown extract-html action: bogus_action"),
            ("citations", "unknown citations action: bogus_action"),
            ("safety", "unknown safety action: bogus_action"),
            ("lexical", "unknown lexical action: bogus_action"),
            ("authority", "unknown authority action: bogus_action"),
            ("dedup", "unknown dedup action: bogus_action"),
            ("rerank", "unknown rerank action: bogus_action"),
            ("travel", "unknown travel action: bogus_action"),
            ("readers", "unknown readers action: bogus_action"),
            ("engine-ops", "unknown engine_ops action: bogus_action"),
            ("fetch-ops", "unknown fetch_ops action: bogus_action"),
            ("search-ops", "unknown search_ops action: bogus_action"),
            ("host-search", "unknown host_search action: bogus_action"),
        ] {
            assert_eq!(
                dispatch_op(op, &bad_action).unwrap_err(),
                expected_prefix,
                "op={op}"
            );
        }

        assert_eq!(
            dispatch_op(
                "parse-vertical",
                &json_lite::parse(r#"{"kind":"unknown_v"}"#).unwrap()
            )
            .unwrap_err(),
            "unknown vertical kind: unknown_v"
        );
        assert_eq!(
            dispatch_op(
                "parse-provider",
                &json_lite::parse(r#"{"provider":"unknown_p"}"#).unwrap()
            )
            .unwrap_err(),
            "unknown provider: unknown_p"
        );
    }
}
