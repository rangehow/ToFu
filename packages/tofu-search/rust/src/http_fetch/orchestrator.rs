use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;

use crate::formatting::{
    format_search_for_tool_response, EngineErrorFact, FormatOptions, SearchDiagnostics,
    UnverifiedCandidate,
};
use crate::free_references::{positive_site_hosts, JournalIssue};
use crate::fusion::{
    attach_similar_snippets, dedup_candidates_by_full_content, group_candidates_by_content,
    rank_candidates, CandidateAccumulator, SearchCandidate,
};
use crate::public_job_boards::ashby_board_scope;
use crate::quality::{
    classify_relevance, is_established_evidence, partition_fetchable, unrelated_serp_evidence,
    RowFields,
};
use crate::query_plan::{
    is_cjk_query, matches_site_constraints, plan_query, site_scopes, SiteScope,
};
use crate::vertical_parsers::EngineRow;

use super::config::*;
use super::SearchRuntime;

pub(super) static ENGINE_HEALTH: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

pub(super) fn engine_is_probe(name: &str) -> bool {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(name)
        .is_some_and(|failed_at| failed_at.elapsed() < ENGINE_PROBE_COOLDOWN)
}

pub(super) fn record_engine_success(name: &str) {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(name);
}

pub(super) fn record_engine_failure(name: &str) {
    let health = ENGINE_HEALTH.get_or_init(|| Mutex::new(HashMap::new()));
    health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(name.to_string(), Instant::now());
}

pub(super) fn defer_pending_engines(
    pending_probe: &HashMap<usize, bool>,
    names_by_id: &HashMap<usize, String>,
    deferred: &mut Vec<(String, &'static str)>,
) {
    for (index, probe) in pending_probe {
        if let Some(name) = names_by_id.get(index) {
            deferred.push((
                name.clone(),
                if *probe {
                    "recovery_pending"
                } else {
                    "wave_deadline"
                },
            ));
        }
    }
}

#[cfg(test)]
pub(super) fn reset_engine_health() {
    if let Some(health) = ENGINE_HEALTH.get() {
        health
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

impl SearchRuntime {
    // ═══════════════════════════════════════════════════════
    //  Async Multi-Engine Web Search Orchestrator
    // ═══════════════════════════════════════════════════════

    /// Run one of the keyless structured APIs as a normal search engine. The
    /// vertical parsers already own endpoint formats and item normalization;
    /// this adapter only projects their items into the shared engine row.
    pub(super) async fn search_vertical_engine(
        &self,
        kind: &str,
        source: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let Some(record) = self.fetch_vertical(kind, query, &[]).await? else {
            return Ok(Vec::new());
        };
        let content = record.content;
        Ok(record
            .items
            .into_iter()
            .take(limit)
            .enumerate()
            .map(|(index, item)| EngineRow {
                title: item.title,
                snippet: item.snippet,
                url: item.url,
                source: source.to_string(),
                full_content: if index == 0 {
                    content.clone()
                } else {
                    String::new()
                },
                published_date: item.year,
                upstream_engines: vec![source.to_string()],
                engine_count: 1,
            })
            .collect())
    }

    pub(super) async fn search_engine(
        &self,
        name: &str,
        req: &SearchRequest,
        limit: usize,
    ) -> Result<(Vec<EngineRow>, Vec<String>), String> {
        let q = req.query.as_str();
        let freshness = req.freshness.as_str();
        let rows = match name {
            "Bing" => self.search_bing(q, limit, freshness).await,
            "Sogou" => self.search_sogou(q, limit).await,
            "Baidu" => self.search_baidu(q, limit).await,
            "Brave" => self.search_brave(q, limit, freshness).await,
            "DuckDuckGo" | "DDG" => self.search_ddg(q, limit, freshness).await,
            "Marginalia" => self.search_marginalia(q, limit).await,
            "Wikipedia" => {
                self.search_vertical_engine("wikipedia", "Wikipedia", q, limit)
                    .await
            }
            "HackerNews" => {
                self.search_vertical_engine("hackernews", "Hacker News", q, limit)
                    .await
            }
            "StackOverflow" => {
                self.search_vertical_engine("stackoverflow", "Stack Overflow", q, limit)
                    .await
            }
            "EU Official Journal" => {
                let Some(issue) = JournalIssue::from_query(&plan_query(q, &self.config.language))
                else {
                    return Ok((Vec::new(), Vec::new()));
                };
                let row = match self.search_journal_cellar(&issue).await {
                    Ok(row) => row,
                    Err(cellar) => self
                        .search_journal_html(&issue)
                        .await
                        .map_err(|html| format!("{cellar}; {html}"))?,
                };
                return Ok((vec![row], Vec::new()));
            }
            "Wikipedia references" => {
                return self.search_wikipedia_references(q, limit, freshness).await
            }
            "Ashby public board" => {
                let scopes = site_scopes(q);
                let boards: std::collections::BTreeSet<_> = scopes
                    .iter()
                    .filter(|scope| !scope.excluded)
                    .filter_map(|scope| ashby_board_scope(&scope.scope))
                    .collect();
                let results = join_all(
                    boards
                        .into_iter()
                        .map(|board| self.search_ashby_board(board, q, limit)),
                )
                .await;
                let mut rows = Vec::new();
                let mut failures = Vec::new();
                let mut completed_board = false;
                for result in results {
                    match result {
                        Ok(postings) => {
                            rows.extend(postings);
                            completed_board = true;
                        }
                        Err(error) => failures.push(error),
                    }
                }
                if !completed_board && !failures.is_empty() {
                    return Err(failures.join("; "));
                }
                let mut warnings = Vec::new();
                if !failures.is_empty() {
                    warnings.push("upstream_unavailable".into());
                }
                if !freshness.is_empty() {
                    warnings.push("freshness_unsupported".into());
                }
                return Ok((rows, warnings));
            }
            "Mwmbl" => {
                let rows = self.search_mwmbl(q, limit).await?;
                let warnings = if freshness.is_empty() {
                    Vec::new()
                } else {
                    vec!["freshness_unsupported".into()]
                };
                return Ok((rows, warnings));
            }
            "Yahoo Japan" => {
                let rows = self.search_yahoo_japan(q, limit).await?;
                let warnings = if freshness.is_empty() {
                    Vec::new()
                } else {
                    vec!["freshness_unsupported".into()]
                };
                return Ok((rows, warnings));
            }
            "SearXNG" => {
                let batch = self.searxng_batch(q, limit, freshness).await?;
                return Ok((batch.rows, batch.warnings));
            }
            other if other.starts_with("GATEWAY:") => {
                self.search_gateway_source(&other["GATEWAY:".len()..], q, limit, freshness)
                    .await
            }
            other if other.starts_with("API:") => {
                let provider = &other["API:".len()..];
                let key = match provider {
                    "tavily" => self.config.tavily_api_key.as_deref(),
                    "brave_api" => self.config.brave_api_key.as_deref(),
                    "exa" => self.config.exa_api_key.as_deref(),
                    "serper" => self.config.serper_api_key.as_deref(),
                    "bocha" => self.config.bocha_api_key.as_deref(),
                    _ => None,
                }
                .ok_or("not_configured")?;
                self.search_byok_provider(provider, q, limit, freshness, req.fetch_pages, key)
                    .await
            }
            _ => Err(format!("unknown engine: {name}")),
        }?;
        Ok((rows, Vec::new()))
    }

    pub(super) fn established_engine_row(
        &self,
        row: &EngineRow,
        query: &str,
        scopes: &[SiteScope],
    ) -> bool {
        if !matches_site_constraints(&row.url, scopes)
            || crate::safety::url_is_blocked(&row.url, &self.config.safety.skip_domains)
        {
            return false;
        }
        let fields = RowFields {
            title: &row.title,
            snippet: &row.snippet,
            url: &row.url,
            full_content: &row.full_content,
            source: &row.source,
        };
        let evidence = classify_relevance(&fields, query);
        unrelated_serp_evidence(query, &[fields]).is_none()
            && is_established_evidence(
                &evidence.status,
                query,
                &row.full_content,
                evidence.cross_language,
            )
    }

    pub async fn web_search(&self, req: &SearchRequest) -> SearchResponse {
        self.web_search_with_progress(req, None).await
    }

    /// Search while emitting each engine's established rows as they arrive.
    /// A caller racing another content lane can merge rows that were already
    /// observed before the winner returned; it never has to wait for them.
    pub async fn web_search_with_progress(
        &self,
        req: &SearchRequest,
        progress: Option<tokio::sync::mpsc::UnboundedSender<Vec<EngineRow>>>,
    ) -> SearchResponse {
        let plan = plan_query(&req.query, &self.config.language);
        let max_results = req.max_results.clamp(1, 20);
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(self.config.search_deadline_secs.max(1));
        // The wave deadline is a soft cap: once an established row exists the
        // wave stops waiting. While nothing established has arrived, a slow
        // engine may still be the only usable source, so it gets the request
        // timeout instead of being cancelled with the wave.
        let hard_deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.timeout_secs.max(1));

        if plan.exceeds_max_chars {
            let diag = SearchDiagnostics {
                reason: "query_too_long".into(),
                reason_detail: format!(
                    "Query length exceeds {} chars.",
                    crate::query_plan::MAX_QUERY_CHARS
                ),
                ..Default::default()
            };
            let formatted = format_search_for_tool_response(
                &[],
                Some(&diag),
                &req.query,
                &FormatOptions {
                    max_total_content_chars: req.content_budget_chars,
                    fetch_tool_name: req.fetch_tool_name.clone(),
                    ..Default::default()
                },
            );
            return SearchResponse {
                results: Vec::new(),
                diagnostics: diag,
                formatted,
            };
        }

        // Determine engine list
        let mut engine_names: Vec<String> = if !req.engines.is_empty() {
            req.engines.clone()
        } else {
            let mut list = Vec::new();
            for (prov, key) in [
                ("tavily", &self.config.tavily_api_key),
                ("brave_api", &self.config.brave_api_key),
                ("exa", &self.config.exa_api_key),
                ("serper", &self.config.serper_api_key),
                ("bocha", &self.config.bocha_api_key),
            ] {
                if key.is_some() {
                    list.push(format!("API:{prov}"));
                }
            }
            if self.config.gateway_url.is_some() && self.config.gateway_api_key.is_some() {
                for src in &self.config.gateway_sources {
                    list.push(format!("GATEWAY:{src}"));
                }
            }
            if self.config.searxng_url.is_some() {
                list.push("SearXNG".into());
            }
            list.push("DuckDuckGo".into());
            list.push("Bing".into());
            if is_cjk_query(&req.query) {
                list.push("Sogou".into());
                list.push("Baidu".into());
            }
            list.push("Brave".into());
            list.push("Marginalia".into());
            list.push("Mwmbl".into());
            list.push("Wikipedia".into());
            let has_ashby_board = plan
                .site_scopes
                .iter()
                .any(|scope| !scope.excluded && ashby_board_scope(&scope.scope).is_some());
            if has_ashby_board {
                list.push("Ashby public board".into());
            } else if JournalIssue::from_query(&plan).is_some() {
                list.push("EU Official Journal".into());
            } else if !positive_site_hosts(&plan.site_scopes).is_empty() {
                list.push("Wikipedia references".into());
            }
            list
        };
        let mut selected = HashSet::new();
        engine_names.retain(|name| selected.insert(name.clone()));

        let run_engine = |name: String| async move {
            let outcome = tokio::time::timeout_at(
                hard_deadline,
                self.search_engine(&name, req, max_results * 2),
            )
            .await;
            (name, outcome)
        };

        let sole_publisher =
            req.engines.is_empty() && req.freshness.is_empty() && plan.site_scopes.len() == 1;
        let journal = sole_publisher
            .then(|| {
                engine_names
                    .iter()
                    .position(|name| name == "EU Official Journal")
            })
            .flatten()
            .map(|index| engine_names.remove(index));
        let (mut engine_outputs, mut deferred_engines) = if let Some(journal) = journal {
            let general = join_all(engine_names.into_iter().map(run_engine));
            let exact = run_engine(journal);
            tokio::pin!(exact, general);
            let outputs = tokio::select! {
                biased;
                result = &mut exact => {
                    if matches!(&result.1, Ok(Ok((rows, _))) if rows.iter().any(|row| {
                        self.established_engine_row(row, &req.query, &plan.site_scopes)
                    }))
                    {
                        vec![result]
                    } else {
                        let mut outputs = general.await;
                        outputs.push(result);
                        outputs
                    }
                }
                mut outputs = &mut general => {
                    outputs.push(exact.await);
                    outputs
                }
            };
            (outputs, Vec::new())
        } else {
            let mut pending = FuturesUnordered::new();
            let mut pending_probe: HashMap<usize, bool> = HashMap::new();
            let mut names_by_id: HashMap<usize, String> = HashMap::new();
            for (index, name) in engine_names.into_iter().enumerate() {
                pending_probe.insert(index, engine_is_probe(&name));
                names_by_id.insert(index, name.clone());
                let future = run_engine(name);
                pending.push(async move { (index, future.await) });
            }
            let mut outputs = Vec::new();
            let mut deferred_engines = Vec::new();
            let mut got_usable = false;
            loop {
                let wait_until = if got_usable { deadline } else { hard_deadline };
                let next = tokio::time::timeout_at(wait_until, pending.next()).await;
                let Some((index, (name, outcome))) = (match next {
                    Ok(next) => next,
                    Err(_) => {
                        defer_pending_engines(&pending_probe, &names_by_id, &mut deferred_engines);
                        break;
                    }
                }) else {
                    break;
                };
                pending_probe.remove(&index);
                names_by_id.remove(&index);
                match &outcome {
                    Ok(Ok((rows, _))) => {
                        record_engine_success(&name);
                        // A row that the relevance gate will not establish is
                        // not a reason to stop waiting for a real source.
                        got_usable |= rows.iter().any(|row| {
                            self.established_engine_row(row, &req.query, &plan.site_scopes)
                        });
                        if let Some(progress) = progress.as_ref() {
                            let established: Vec<EngineRow> = rows
                                .iter()
                                .filter(|row| {
                                    self.established_engine_row(row, &req.query, &plan.site_scopes)
                                })
                                .cloned()
                                .collect();
                            if !established.is_empty() {
                                let _ = progress.send(established);
                            }
                        }
                    }
                    Ok(Err(_)) => record_engine_failure(&name),
                    // The wave deadline is not evidence that the engine is
                    // unhealthy. Treating a slow engine as failed demotes it
                    // to a probe for two minutes, and deferred probes are
                    // dropped without ever running; one cold start then hides
                    // the engine from every following query. Only a real
                    // engine error records a failure.
                    Err(_) => {}
                }
                outputs.push((name, outcome));
                if got_usable && pending_probe.values().all(|probe| *probe) {
                    defer_pending_engines(&pending_probe, &names_by_id, &mut deferred_engines);
                    break;
                }
            }
            (outputs, deferred_engines)
        };

        // The self-hosted engines are the default. If none produced an
        // established row, use the keyless Exa MCP lane before accepting an
        // empty/weak result. Explicit engine selections stay exact.
        let has_established = engine_outputs.iter().any(|(_, outcome)| {
            matches!(
                outcome,
                Ok(Ok((rows, _)))
                    if rows.iter().any(|row| self.established_engine_row(
                        row,
                        &req.query,
                        &plan.site_scopes,
                    ))
            )
        });
        if !has_established && req.engines.is_empty() && tokio::time::Instant::now() < hard_deadline
        {
            let exa = tokio::time::timeout_at(
                hard_deadline,
                self.search_exa_mcp(&req.query, max_results),
            )
            .await;
            if let Ok(Ok(rows)) = exa {
                if !rows.is_empty() {
                    engine_outputs.push(("Exa MCP".into(), Ok(Ok((rows, Vec::new())))));
                    deferred_engines.clear();
                }
            }
        }

        let mut diag = SearchDiagnostics::default();
        diag.deadline_hit |= !deferred_engines.is_empty();
        for (name, reason) in deferred_engines {
            diag.engine_unavailable
                .entry(name)
                .or_insert_with(|| reason.to_string());
        }
        let mut acc = CandidateAccumulator::new(
            &req.query,
            plan.site_scopes.clone(),
            req.fetch_pages,
            self.config.max_chars,
        );

        for (ename, outcome) in engine_outputs {
            let Ok(outcome) = outcome else {
                diag.deadline_hit = true;
                diag.engine_error_facts
                    .insert(ename.clone(), EngineErrorFact::Timeout);
                diag.engine_errors
                    .insert(ename, "search deadline expired".into());
                continue;
            };
            match outcome {
                Ok((rows, warnings)) => {
                    if !warnings.is_empty() {
                        diag.engine_warnings.insert(ename.clone(), warnings);
                    }
                    if rows.is_empty() {
                        diag.engine_empty.push(ename);
                    } else {
                        let candidates: Vec<SearchCandidate> = rows
                            .into_iter()
                            .filter(|r| {
                                !crate::safety::url_is_blocked(
                                    &r.url,
                                    &self.config.safety.skip_domains,
                                )
                            })
                            .map(|r| SearchCandidate {
                                title: r.title,
                                snippet: r.snippet,
                                url: r.url,
                                source: r.source,
                                full_content: r.full_content,
                                published_date: r.published_date,
                                upstream_engines: r.upstream_engines,
                                engine_count: r.engine_count,
                                ..Default::default()
                            })
                            .collect();
                        let evidence: Vec<_> = candidates
                            .iter()
                            .map(|row| RowFields {
                                title: &row.title,
                                snippet: &row.snippet,
                                url: &row.url,
                                full_content: &row.full_content,
                                source: &row.source,
                            })
                            .collect();
                        if unrelated_serp_evidence(&req.query, &evidence).is_some() {
                            diag.engine_unavailable
                                .insert(ename, "unrelated_serp".into());
                            continue;
                        }
                        diag.engine_ok.push(ename.clone());
                        acc.add_batch(candidates, &ename);
                    }
                }
                Err(err) => {
                    if err == "not_configured" || err == "rate_limited" {
                        diag.engine_unavailable.insert(ename, err);
                    } else {
                        let fact = if err.contains("timeout") {
                            EngineErrorFact::Timeout
                        } else {
                            EngineErrorFact::Error
                        };
                        diag.engine_error_facts.insert(ename.clone(), fact);
                        diag.engine_errors.insert(ename, err);
                    }
                }
            }
        }
        diag.constraint_rejected = acc.constraint_rejected;

        // Pre-fetch gate + parallel page fetch
        let mut candidates = acc.unique_results;
        if req.fetch_pages && !candidates.is_empty() && tokio::time::Instant::now() < deadline {
            let pairs: Vec<(String, String)> = candidates
                .iter()
                .map(|c| (c.title.clone(), c.snippet.clone()))
                .collect();
            let (to_fetch_idx, _) = partition_fetchable(&req.query, &pairs, 2, 3);
            let fetch_limit = to_fetch_idx.into_iter().take(max_results + 2);
            let mut fetch_futs = Vec::new();
            for idx in fetch_limit {
                if !candidates[idx].full_content.is_empty() {
                    continue;
                }
                let url = candidates[idx].url.clone();
                let opts = FetchOptions {
                    max_chars: self.config.max_chars,
                    ..FetchOptions::default()
                };
                fetch_futs.push(async move {
                    let res = tokio::time::timeout_at(deadline, self.fetch_page(&url, &opts)).await;
                    (idx, res)
                });
            }
            for (idx, fres) in join_all(fetch_futs).await {
                let Ok(fres) = fres else {
                    diag.deadline_hit = true;
                    continue;
                };
                if let Some(content) = fres.content {
                    candidates[idx].full_content = content;
                    if candidates[idx].published_date.is_empty() && !fres.publish_date.is_empty() {
                        candidates[idx].published_date = fres.publish_date;
                    }
                    // Re-classify relevance with fetched body
                    let rf = crate::quality::RowFields {
                        title: &candidates[idx].title,
                        snippet: &candidates[idx].snippet,
                        url: &candidates[idx].url,
                        full_content: &candidates[idx].full_content,
                        source: &candidates[idx].source,
                    };
                    let mut ev = crate::quality::classify_relevance(&rf, &req.query);
                    ev.provider = candidates[idx].source.clone();
                    ev.query = req.query.clone();
                    candidates[idx].relevance = ev.status.clone();
                    candidates[idx].relevance_evidence = Some(ev);
                }
            }
        }

        // Group similar snippets, dedup full content, rank, split established vs unverified
        let groups = group_candidates_by_content(&candidates, 0.45);
        let reps: Vec<SearchCandidate> = groups
            .iter()
            .filter_map(|g| g.first().map(|&idx| candidates[idx].clone()))
            .collect();
        let deduped = dedup_candidates_by_full_content(reps, 0.78);
        let ranked = rank_candidates(&req.query, &deduped, max_results.max(deduped.len()), None)
            .unwrap_or(deduped);

        let mut established = Vec::new();
        let mut unverified = Vec::new();
        for c in ranked {
            let cross_lang = c
                .relevance_evidence
                .as_ref()
                .is_some_and(|e| e.cross_language);
            if is_established_evidence(&c.relevance, &req.query, &c.full_content, cross_lang) {
                established.push(c);
            } else {
                unverified.push(c);
            }
        }
        established.truncate(max_results);
        let excluded: Vec<String> = unverified.iter().map(|c| c.url.clone()).collect();
        attach_similar_snippets(
            &mut established,
            &candidates,
            &groups,
            max_results,
            &excluded,
        );

        diag.unverified_count = unverified.len();
        diag.unverified_candidates = unverified
            .iter()
            .take(max_results)
            .map(|c| UnverifiedCandidate {
                url: c.url.clone(),
                title: c.title.clone(),
                similar_snippets: c.similar_snippets.clone(),
                similar_snippets_omitted: c.similar_snippets_omitted,
            })
            .collect();
        if established.is_empty() {
            diag.reason = if (!diag.engine_errors.is_empty() || !diag.engine_unavailable.is_empty())
                && diag.engine_ok.is_empty()
                && diag.engine_empty.is_empty()
            {
                "network_error".into()
            } else if diag.unverified_count > 0 {
                "no_usable_evidence".into()
            } else {
                "empty".into()
            };
        }

        let formatted = format_search_for_tool_response(
            &established,
            Some(&diag),
            &req.query,
            &FormatOptions {
                max_total_content_chars: req.content_budget_chars,
                fetch_tool_name: req.fetch_tool_name.clone(),
                ..Default::default()
            },
        );

        SearchResponse {
            results: established,
            diagnostics: diag,
            formatted,
        }
    }
}
