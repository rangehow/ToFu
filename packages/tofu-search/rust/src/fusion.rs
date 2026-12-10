//! Multi-engine result fusion, candidate accumulation, deduplication, and full
//! BM25 + RRF + authority + entity/domain-diversity ranking pipeline.
//!
//! Pure-Rust port of:
//! - `tofu_search/search/candidates.py` (`CandidateAccumulator`)
//! - `tofu_search/search/rerank.py` (`_rank_candidates`, `rerank_by_bm25`, `rerank_by_scores`)
//! - `tofu_search/search/dedup.py` (`dedup_by_full_content`, `attach_similar_snippets`)

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::authority;
use crate::bm25;
use crate::dedup;
use crate::lexical::{query_subject, tokenize};
use crate::quality::{
    classify_relevance, is_established_evidence, serp_status_rank, RelevanceEvidence, RowFields,
};
use crate::query_plan::{matches_site_constraints, site_scopes, SiteScope};
use crate::rerank::{self, EntityOutcome};
use crate::urlkey;

/// Shared rank offset for Reciprocal Rank Fusion (`rerank.RRF_RANK_OFFSET`).
pub const RRF_RANK_OFFSET: f64 = 60.0;
/// Weight applied to upstream RRF scores in body-evidence ranking (`rerank.RRF_WEIGHT`).
pub const RRF_WEIGHT: f64 = 8.0;
/// Bonus when fetched full page content is available (`rerank.CONTENT_AVAILABLE_BOOST`).
pub const CONTENT_AVAILABLE_BOOST: f64 = 0.25;

/// Authority adjustment ceilings (`authority.AUTHORITY_BOOST`).
pub fn authority_boost(tier: &str) -> f64 {
    match tier {
        "query_match" => 2.5,
        "reference_host" => 1.2,
        "aggregator_hint" => -1.5,
        _ => 0.0,
    }
}

/// Human-readable authority label (`authority.authority_label`).
pub fn authority_label(url: &str, query: &str) -> &'static str {
    match authority::classify_authority(url, query).unwrap_or("neutral") {
        "query_match" => "Unverified — query/host token match",
        "reference_host" => "Unverified — reference/documentation host heuristic",
        "aggregator_hint" => "Unverified — aggregator-like domain name",
        _ => "",
    }
}

/// Lightweight discovered candidate attached as a similar snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimilarSnippet {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub source: String,
    pub source_rank: Option<usize>,
    pub relevance: String,
}

/// Normalized search result candidate flowing through accumulation, dedup,
/// ranking, and formatting.
#[derive(Debug, Clone, Default)]
pub struct SearchCandidate {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub source: String,
    pub sources: Vec<String>,
    pub upstream_engines: Vec<String>,
    pub duplicate_urls: Vec<String>,
    pub full_content: String,
    pub published_date: String,
    pub publish_date: String,
    pub modified_date: String,
    pub retrieved_at: String,
    pub fetch_status: String,
    pub engine_count: usize,
    pub rrf_score: f64,
    pub source_rank: Option<usize>,
    pub relevance: String,
    pub relevance_evidence: Option<RelevanceEvidence>,
    pub similar_snippets: Vec<SimilarSnippet>,
    pub similar_snippets_omitted: usize,
}

impl SearchCandidate {
    pub fn row_fields(&self) -> RowFields<'_> {
        RowFields {
            title: &self.title,
            snippet: &self.snippet,
            url: &self.url,
            full_content: &self.full_content,
            source: &self.source,
        }
    }

    pub fn annotate_relevance(&mut self, query: &str) {
        let ev = classify_relevance(&self.row_fields(), query);
        self.relevance = ev.status.clone();
        self.relevance_evidence = Some(ev);
    }

    fn serp_status(&self) -> &str {
        self.relevance_evidence
            .as_ref()
            .map_or("unverified", |ev| ev.serp.status.as_str())
    }
}

/// One raw admitted listing for engine-breakdown diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedSummary {
    pub url: String,
    pub title: String,
    pub source: String,
}

/// Invocation-local engine evidence accumulation under a canonical URL index
/// (`candidates.CandidateAccumulator`).
#[derive(Debug, Clone)]
pub struct CandidateAccumulator {
    pub query: String,
    pub constraint_scopes: Vec<SiteScope>,
    pub fetch_pages: bool,
    pub max_chars: usize,
    by_url: HashMap<String, usize>,
    pub all_results: Vec<AdmittedSummary>,
    pub unique_results: Vec<SearchCandidate>,
    pub constraint_rejected: usize,
}

impl CandidateAccumulator {
    pub fn new(
        query: impl Into<String>,
        constraint_scopes: Vec<SiteScope>,
        fetch_pages: bool,
        max_chars: usize,
    ) -> Self {
        Self {
            query: query.into(),
            constraint_scopes,
            fetch_pages,
            max_chars,
            by_url: HashMap::new(),
            all_results: Vec::new(),
            unique_results: Vec::new(),
            constraint_rejected: 0,
        }
    }

    /// Merge received rows from one engine batch and return indices into
    /// `self.unique_results` for newly admitted unique URLs.
    pub fn add_batch(&mut self, batch: Vec<SearchCandidate>, engine_tag: &str) -> Vec<usize> {
        let mut new_indices = Vec::new();
        let mut admitted_batch = Vec::new();

        for (idx0, mut row) in batch.into_iter().enumerate() {
            let rank = idx0 + 1;
            row.similar_snippets.clear();
            row.similar_snippets_omitted = 0;

            // `fetch_pages` gates the separate page-fetch pass. It must not
            // discard content the provider already returned (a Wikipedia lead
            // or a structured API record): that text is evidence the tool can
            // read without another request. It is still bounded here.
            if row.full_content.chars().count() > self.max_chars {
                row.full_content = row.full_content.chars().take(self.max_chars).collect();
            }

            if !matches_site_constraints(&row.url, &self.constraint_scopes) {
                self.constraint_rejected += 1;
                continue;
            }

            admitted_batch.push(AdmittedSummary {
                url: row.url.clone(),
                title: row.title.clone(),
                source: row.source.clone(),
            });

            row.annotate_relevance(&self.query);
            let key = urlkey::canonical_url_key(&row.url);

            let source_label = if !engine_tag.is_empty() {
                engine_tag.to_string()
            } else if !row.source.is_empty() {
                row.source.clone()
            } else {
                "Unknown".to_string()
            };

            if let Some(&existing_idx) = self.by_url.get(&key) {
                let mut kept = self.unique_results[existing_idx].clone();
                if kept.sources.is_empty() {
                    let fallback = if kept.source.is_empty() {
                        "Unknown".to_string()
                    } else {
                        kept.source.clone()
                    };
                    kept.sources.push(fallback);
                }
                if !kept.sources.contains(&source_label) {
                    kept.sources.push(source_label.clone());
                    kept.rrf_score += 1.0 / (RRF_RANK_OFFSET + rank as f64);
                }
                kept.engine_count = kept
                    .sources
                    .len()
                    .max(kept.engine_count.max(1))
                    .max(row.engine_count.max(1));

                if serp_status_rank(row.serp_status()) > serp_status_rank(kept.serp_status()) {
                    kept.title = row.title;
                    kept.snippet = row.snippet;
                    kept.source = if row.source.is_empty() {
                        source_label
                    } else {
                        row.source
                    };
                    kept.source_rank = Some(rank);
                }
                if !row.full_content.is_empty() && kept.full_content.is_empty() {
                    kept.full_content = row.full_content;
                }
                kept.annotate_relevance(&self.query);
                self.unique_results[existing_idx] = kept;
            } else {
                let mut sources = Vec::new();
                for s in row.sources.into_iter().chain(std::iter::once(source_label)) {
                    if !s.is_empty() && !sources.contains(&s) {
                        sources.push(s);
                    }
                }
                row.engine_count = sources.len().max(row.engine_count.max(1));
                row.sources = sources;
                row.rrf_score += 1.0 / (RRF_RANK_OFFSET + rank as f64);
                row.source_rank = Some(rank);

                let pos = self.unique_results.len();
                self.by_url.insert(key, pos);
                self.unique_results.push(row);
                new_indices.push(pos);
            }
        }

        self.all_results.extend(admitted_batch);
        new_indices
    }

    /// Admit a fetched deep link against the query and canonical URL index
    /// (`candidates.CandidateAccumulator.admit_deep_result`).
    pub fn admit_deep_result(&mut self, mut result: SearchCandidate) -> bool {
        result.similar_snippets.clear();
        result.similar_snippets_omitted = 0;
        if !matches_site_constraints(&result.url, &self.constraint_scopes) {
            self.constraint_rejected += 1;
            return false;
        }
        result.annotate_relevance(&self.query);
        let key = urlkey::canonical_url_key(&result.url);
        if self.by_url.contains_key(&key) {
            return false;
        }
        let pos = self.unique_results.len();
        self.by_url.insert(key, pos);
        self.unique_results.push(result);
        true
    }
}

/// Group candidates by title+snippet Jaccard overlap (`dedup.group_by_content`).
pub fn group_candidates_by_content(
    candidates: &[SearchCandidate],
    threshold: f64,
) -> Vec<Vec<usize>> {
    let texts: Vec<String> = candidates
        .iter()
        .map(|r| format!("{} {}", r.title.trim(), r.snippet.trim()))
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    dedup::group_indices(&refs, threshold)
}

fn merge_duplicate_evidence(kept: &mut SearchCandidate, duplicate: &SearchCandidate) {
    let mut sources = Vec::new();
    for res in [&*kept, duplicate] {
        let iter: Vec<&str> = if !res.sources.is_empty() {
            res.sources.iter().map(String::as_str).collect()
        } else if !res.source.is_empty() {
            vec![res.source.as_str()]
        } else {
            Vec::new()
        };
        for s in iter {
            if !s.is_empty() && !sources.iter().any(|existing: &String| existing == s) {
                sources.push(s.to_string());
            }
        }
    }
    if !sources.is_empty() {
        kept.engine_count = sources
            .len()
            .max(kept.engine_count.max(1))
            .max(duplicate.engine_count.max(1));
        kept.sources = sources;
    }
    if !duplicate.url.is_empty()
        && duplicate.url != kept.url
        && !kept.duplicate_urls.contains(&duplicate.url)
    {
        kept.duplicate_urls.push(duplicate.url.clone());
    }
}

/// Remove fetched mirrors/syndicated near-copies while preserving merged
/// provenance (`dedup.dedup_by_full_content`).
pub fn dedup_candidates_by_full_content(
    candidates: Vec<SearchCandidate>,
    threshold: f64,
) -> Vec<SearchCandidate> {
    if candidates.len() <= 1 {
        return candidates;
    }
    let texts: Vec<&str> = candidates.iter().map(|r| r.full_content.as_str()).collect();
    let decisions = dedup::full_content_duplicates(&texts, threshold);
    let mut kept: Vec<SearchCandidate> = Vec::with_capacity(candidates.len());
    for (row, dup_of) in candidates.into_iter().zip(decisions) {
        match dup_of {
            None => kept.push(row),
            Some(kept_pos) => {
                if let Some(target) = kept.get_mut(kept_pos) {
                    merge_duplicate_evidence(target, &row);
                }
            }
        }
    }
    kept
}

/// Attach observed similar-snippet candidates round-robin within a shared budget
/// (`dedup.attach_similar_snippets`).
pub fn attach_similar_snippets(
    results: &mut [SearchCandidate],
    pool: &[SearchCandidate],
    groups: &[Vec<usize>],
    max_candidates: usize,
    excluded_urls: &[String],
) {
    let mut url_to_group: HashMap<&str, usize> = HashMap::new();
    for (gidx, group) in groups.iter().enumerate() {
        for &cand_idx in group {
            if let Some(cand) = pool.get(cand_idx) {
                url_to_group.insert(cand.url.as_str(), gidx);
            }
        }
    }

    let mut seen: HashSet<String> = results.iter().map(|r| r.url.clone()).collect();
    for u in excluded_urls {
        seen.insert(u.clone());
    }
    for res in results.iter_mut() {
        res.similar_snippets.clear();
        res.similar_snippets_omitted = 0;
        for dup in &res.duplicate_urls {
            seen.insert(dup.clone());
        }
    }

    let mut pending: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut claimed: HashSet<usize> = HashSet::new();
    for (ridx, res) in results.iter().enumerate() {
        let Some(&gidx) = url_to_group.get(res.url.as_str()) else {
            continue;
        };
        if !claimed.insert(gidx) {
            continue;
        }
        let unseen: Vec<usize> = groups[gidx]
            .iter()
            .copied()
            .filter(|&cidx| pool.get(cidx).is_some_and(|c| !seen.contains(&c.url)))
            .collect();
        pending.push((ridx, unseen));
    }

    let mut remaining = max_candidates;
    let max_len = pending
        .iter()
        .map(|(_, rows)| rows.len())
        .max()
        .unwrap_or(0);
    for round in 0..max_len {
        if remaining == 0 {
            break;
        }
        for (ridx, rows) in &pending {
            if round >= rows.len() {
                continue;
            }
            let cand = &pool[rows[round]];
            if seen.contains(&cand.url) {
                continue;
            }
            results[*ridx].similar_snippets.push(SimilarSnippet {
                url: cand.url.clone(),
                title: cand.title.clone(),
                snippet: cand.snippet.clone(),
                source: cand.source.clone(),
                source_rank: cand.source_rank,
                relevance: cand.relevance.clone(),
            });
            seen.insert(cand.url.clone());
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }

    for (ridx, rows) in &pending {
        let omitted = rows
            .iter()
            .filter(|&&cidx| !seen.contains(&pool[cidx].url))
            .count();
        results[*ridx].similar_snippets_omitted = omitted;
    }
}

/// Rank candidates with BM25, authority/RRF/content priors, snippet-only RRF
/// fusion, and entity/domain diversification (`rerank._rank_candidates`).
///
/// Returns ordered indices into `candidates` (length `<= top_k`).
pub fn rank_candidate_indices(
    query: &str,
    candidates: &[SearchCandidate],
    top_k: usize,
    semantic_scores: Option<&[f64]>,
) -> Result<Vec<usize>, String> {
    if let Some(scores) = semantic_scores {
        if scores.len() != candidates.len() || scores.iter().any(|v| !v.is_finite()) {
            return Err("Expected one finite relevance score per candidate".to_string());
        }
    }
    if candidates.is_empty() || top_k == 0 {
        return Ok(Vec::new());
    }

    let subject = query_subject(query);
    let query_tokens = tokenize(&subject);
    if query_tokens.is_empty() {
        return Ok((0..candidates.len().min(top_k)).collect());
    }

    // Deterministic unique query terms.
    let query_terms: Vec<String> = query_tokens
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut fuse_snippet_ranks = !candidates.iter().any(|r| !r.full_content.is_empty())
        && candidates.iter().any(|r| r.rrf_score != 0.0);

    let doc_texts: Vec<String> = candidates
        .iter()
        .map(|r| {
            rerank::build_doc_text(
                (!r.full_content.is_empty()).then_some(r.full_content.as_str()),
                Some(r.title.as_str()),
                Some(r.snippet.as_str()),
                query,
            )
        })
        .collect();

    let bm25_vals = bm25::bm25_scores(&query_terms, &doc_texts);

    let mut scored: Vec<(f64, usize)> = Vec::with_capacity(candidates.len());
    let mut native_eligible: HashSet<usize> = HashSet::new();

    for (i, (cand, raw_bm25)) in candidates.iter().zip(bm25_vals).enumerate() {
        if raw_bm25 > 0.0 {
            native_eligible.insert(i);
        }
        let mut score = if let Some(sem) = semantic_scores {
            sem[i]
        } else {
            raw_bm25
        };

        if semantic_scores.is_none() && score > 0.0 {
            let tier = authority::classify_authority(&cand.url, &subject).unwrap_or("neutral");
            let prior = authority_boost(tier);
            score += (-score / 2.0).max(prior.min(score));

            if !fuse_snippet_ranks {
                score += cand.rrf_score * RRF_WEIGHT;
                let ec = cand.engine_count.max(1) as f64;
                score += (ec.log2() * 0.3).min(0.9);
            }
            if !cand.full_content.is_empty() {
                score += CONTENT_AVAILABLE_BOOST;
            }
        }
        scored.push((score, i));
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    if semantic_scores.is_some() {
        fuse_snippet_ranks = fuse_snippet_ranks
            && candidates
                .iter()
                .enumerate()
                .any(|(idx, row)| native_eligible.contains(&idx) && row.rrf_score != 0.0);
    }

    if fuse_snippet_ranks {
        let mut lexical_positions: HashMap<usize, usize> = HashMap::with_capacity(scored.len());
        for (rank0, &(_, orig_idx)) in scored.iter().enumerate() {
            lexical_positions.insert(orig_idx, rank0 + 1);
        }
        let mut fused: Vec<(f64, usize)> = Vec::with_capacity(scored.len());
        for (rank0, (score, orig_idx)) in scored.into_iter().enumerate() {
            let rank = rank0 + 1;
            let new_score = if semantic_scores.is_some() || score > 0.0 {
                let upstream = if native_eligible.contains(&orig_idx) {
                    candidates[orig_idx].rrf_score
                } else {
                    0.0
                };
                upstream + 1.0 / (RRF_RANK_OFFSET + rank as f64)
            } else {
                0.0
            };
            fused.push((new_score, orig_idx));
        }
        fused.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| lexical_positions[&a.1].cmp(&lexical_positions[&b.1]))
                .then_with(|| a.1.cmp(&b.1))
        });
        scored = fused;
    }

    let scores_vec: Vec<f64> = scored.iter().map(|&(s, _)| s).collect();
    let urls_vec: Vec<String> = scored
        .iter()
        .map(|&(_, idx)| candidates[idx].url.clone())
        .collect();

    let selected_ranks =
        match rerank::diversify_by_entity(&subject, &scores_vec, &urls_vec, top_k as i64) {
            EntityOutcome::Ranks(ranks) => ranks,
            EntityOutcome::NoDiversify | EntityOutcome::Deferred => {
                rerank::diversify_by_domain(query, &scores_vec, &urls_vec, top_k as i64, 2)
            }
        };

    Ok(selected_ranks
        .into_iter()
        .map(|rank| scored[rank].1)
        .collect())
}

/// Rank candidates and return owned selected rows (`rerank.rerank_by_bm25` /
/// `rerank.rerank_by_scores`).
pub fn rank_candidates(
    query: &str,
    candidates: &[SearchCandidate],
    top_k: usize,
    semantic_scores: Option<&[f64]>,
) -> Result<Vec<SearchCandidate>, String> {
    let indices = rank_candidate_indices(query, candidates, top_k, semantic_scores)?;
    Ok(indices.into_iter().map(|i| candidates[i].clone()).collect())
}

/// Options for end-to-end pure-Rust batch fusion + deduplication + ranking.
#[derive(Debug, Clone)]
pub struct FusePipelineOptions {
    pub max_results: usize,
    pub fetch_pages: bool,
    pub max_chars: usize,
    pub snippet_dedup_threshold: f64,
    pub full_content_dedup_threshold: f64,
    pub rerank: bool,
}

impl Default for FusePipelineOptions {
    fn default() -> Self {
        Self {
            max_results: 6,
            fetch_pages: true,
            max_chars: 20_000,
            snippet_dedup_threshold: 0.45,
            full_content_dedup_threshold: 0.78,
            rerank: true,
        }
    }
}

/// Output of end-to-end pure-Rust fusion, deduplication, and ranking.
#[derive(Debug, Clone)]
pub struct FusePipelineOutput {
    pub results: Vec<SearchCandidate>,
    pub unverified: Vec<SearchCandidate>,
    pub constraint_rejected: usize,
    pub total_unique: usize,
}

/// Execute the full pure-Rust search result pipeline over multi-engine batches:
/// canonical URL dedup + RRF -> snippet grouping -> full-content mirror dedup ->
/// established/unverified split -> BM25+RRF+authority+diversity reranking ->
/// similar-snippet attachment.
pub fn fuse_and_rank_batches(
    query: &str,
    batches: Vec<(String, Vec<SearchCandidate>)>,
    opts: &FusePipelineOptions,
) -> Result<FusePipelineOutput, String> {
    let scopes = site_scopes(query);
    let mut acc = CandidateAccumulator::new(query, scopes, opts.fetch_pages, opts.max_chars);
    for (engine_tag, batch) in batches {
        acc.add_batch(batch, &engine_tag);
    }

    let total_unique = acc.unique_results.len();
    let pool = acc.unique_results;
    let groups = group_candidates_by_content(&pool, opts.snippet_dedup_threshold);

    // Keep each group's representative (plus any candidate that independently
    // carries full_content, preserving fetched evidence as in orchestrator.py).
    let mut representatives: Vec<SearchCandidate> = Vec::new();
    for group in &groups {
        if let Some(&first_idx) = group.first() {
            representatives.push(pool[first_idx].clone());
            for &extra_idx in &group[1..] {
                if !pool[extra_idx].full_content.is_empty() {
                    representatives.push(pool[extra_idx].clone());
                }
            }
        }
    }

    let deduped =
        dedup_candidates_by_full_content(representatives, opts.full_content_dedup_threshold);

    let mut relevant = Vec::new();
    let mut unverified = Vec::new();
    for cand in deduped {
        let cross_lang = cand
            .relevance_evidence
            .as_ref()
            .is_some_and(|ev| ev.cross_language);
        if is_established_evidence(&cand.relevance, query, &cand.full_content, cross_lang) {
            relevant.push(cand);
        } else {
            unverified.push(cand);
        }
    }

    if opts.rerank {
        relevant = rank_candidates(query, &relevant, opts.max_results, None)?;
        if !unverified.is_empty() {
            let unv_len = unverified.len();
            unverified = rank_candidates(query, &unverified, unv_len, None)?;
        }
    } else if relevant.len() > opts.max_results {
        relevant.truncate(opts.max_results);
    }

    let excluded_for_relevant: Vec<String> = unverified.iter().map(|r| r.url.clone()).collect();
    attach_similar_snippets(
        &mut relevant,
        &pool,
        &groups,
        opts.max_results,
        &excluded_for_relevant,
    );

    Ok(FusePipelineOutput {
        results: relevant,
        unverified,
        constraint_rejected: acc.constraint_rejected,
        total_unique,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(title: &str, snippet: &str, url: &str, source: &str) -> SearchCandidate {
        SearchCandidate {
            title: title.into(),
            snippet: snippet.into(),
            url: url.into(),
            source: source.into(),
            ..Default::default()
        }
    }

    #[test]
    fn accumulator_merges_canonical_urls_and_rrf_scores() {
        let mut acc = CandidateAccumulator::new("rust tokio", vec![], true, 20_000);
        let b1 = vec![
            cand(
                "Generic Page",
                "Some text",
                "https://docs.rs/tokio/?utm_source=bing",
                "Bing",
            ),
            cand(
                "Tokio Guide",
                "Rust tokio runtime guide",
                "https://tokio.rs/",
                "Bing",
            ),
        ];
        let b2 = vec![cand(
            "Tokio Rust Docs",
            "Complete rust tokio async runtime reference",
            "https://docs.rs/tokio",
            "Brave",
        )];

        let new1 = acc.add_batch(b1, "Bing");
        assert_eq!(new1, vec![0, 1]);
        let new2 = acc.add_batch(b2, "Brave");
        assert!(new2.is_empty());
        assert_eq!(acc.unique_results.len(), 2);

        let merged = &acc.unique_results[0];
        assert_eq!(merged.sources, vec!["Bing", "Brave"]);
        assert_eq!(merged.engine_count, 2);
        // Stronger SERP from Brave replaces weak/unverified Bing listing
        assert_eq!(merged.title, "Tokio Rust Docs");
        assert_eq!(merged.source, "Brave");
        let expected_rrf = 1.0 / 61.0 + 1.0 / 61.0;
        assert!((merged.rrf_score - expected_rrf).abs() < 1e-12);
    }

    #[test]
    fn rank_candidates_applies_bm25_authority_rrf_and_diversification() {
        let mut c1 = cand(
            "Cloudflare pricing limits",
            "Cloudflare free tier pricing limits for workers",
            "https://www.cloudflare.com/pricing",
            "Bing",
        );
        c1.rrf_score = 1.0 / 61.0;
        let mut c2 = cand(
            "Cloudflare blog pricing",
            "Cloudflare free tier pricing limits explained",
            "https://blog.cloudflare.com/pricing",
            "Bing",
        );
        c2.rrf_score = 1.0 / 62.0;
        let mut c3 = cand(
            "Fastly pricing limits",
            "Fastly free tier pricing limits for edge",
            "https://www.fastly.com/pricing",
            "Brave",
        );
        c3.rrf_score = 1.0 / 63.0;

        let ranked = rank_candidates(
            "compare Cloudflare Fastly free tier pricing limits",
            &[c1, c2, c3],
            2,
            None,
        )
        .unwrap();
        assert_eq!(ranked.len(), 2);
        let urls: Vec<&str> = ranked.iter().map(|r| r.url.as_str()).collect();
        // Multi-entity diversification guarantees both cloudflare and fastly appear in top 2
        assert!(urls.iter().any(|u| u.contains("cloudflare.com")));
        assert!(urls.iter().any(|u| u.contains("fastly.com")));
    }

    #[test]
    fn full_content_dedup_merges_duplicate_urls_and_sources() {
        let body = "Rust async programming uses futures and executors to scale network I/O cleanly across threads.";
        let mut a = cand("Rust Async", "Intro", "https://a.example/rust", "Bing");
        a.full_content = body.into();
        let mut b = cand(
            "Rust Async Mirror",
            "Intro",
            "https://b.example/rust",
            "Brave",
        );
        b.full_content = body.into();

        let kept = dedup_candidates_by_full_content(vec![a, b], 0.78);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].sources, vec!["Bing", "Brave"]);
        assert_eq!(kept[0].duplicate_urls, vec!["https://b.example/rust"]);
    }

    #[test]
    fn fuse_and_rank_end_to_end() {
        let batches = vec![
            (
                "Bing".into(),
                vec![
                    cand(
                        "Tokio Async Runtime",
                        "Rust tokio async runtime tutorial",
                        "https://tokio.rs/tutorial",
                        "Bing",
                    ),
                    cand(
                        "Off topic pasta",
                        "Boil water for pasta",
                        "https://food.example/pasta",
                        "Bing",
                    ),
                ],
            ),
            (
                "Brave".into(),
                vec![cand(
                    "Tokio Async Runtime",
                    "Rust tokio async runtime tutorial",
                    "https://tokio.rs/tutorial?utm_medium=social",
                    "Brave",
                )],
            ),
        ];
        let out = fuse_and_rank_batches(
            "rust tokio tutorial",
            batches,
            &FusePipelineOptions::default(),
        )
        .unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].engine_count, 2);
        assert_eq!(out.unverified.len(), 1);
    }
}
