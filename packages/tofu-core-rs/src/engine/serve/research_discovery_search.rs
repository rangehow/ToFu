//! Resident autonomous discovery: keyword rounds + citation-graph expansion
//! for a direction-only research run. Discovered arXiv papers are fetched,
//! parsed into the owner paper library, and the resulting seed set is
//! committed through storage (which re-pins inputs from the library) before
//! the zero-model harvest job runs.

use super::*;
use sha2::{Digest, Sha256};
use std::io::Read;
use tofu_contracts::research_discovery::RUNS;
use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest, PLAN};
use tofu_research::research::discovery_lit::{
    max_citation_calls, openalex_record, query_families, DiscoveryCorpusState,
};

use super::research_ideate::{arxiv_search, http_get_json, percent_encode};

const MAX_PDF_BYTES: usize = 32 * 1024 * 1024;
const SEARCH_LIMIT_PER_QUERY: usize = 40;

pub(super) fn execute(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) {
    let (cancel, _shutdown_guard) = ctx.linked_shutdown_cancel();
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        job_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    let result = run(ctx, job, job_id, claim, &cancel);
    let (status, error) = match result {
        Ok(()) => ("succeeded", json!({})),
        Err(code) => ("failed", json!({"code": code})),
    };
    finish_worker_job(&ctx.client, job_id, claim, status, error);
}

fn run(
    ctx: &ServeContext,
    job: &Value,
    job_id: &str,
    claim: &WorkerClaim,
    cancel: &CancelToken,
) -> Result<(), String> {
    let owner = ctx.owner_user_id;
    let task = job["payload"]["researchTaskId"]
        .as_str()
        .ok_or("research_search_invalid_job")?;
    if job["userId"] != owner
        || job_id != birth::search_job_id(owner, task)
        || job["taskKind"] != birth::SEARCH_JOB
    {
        return Err("research_search_invalid_job".into());
    }
    let current_claim = || -> Result<(), String> {
        if !cancel.is_cancelled()
            && verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            Ok(())
        } else {
            Err("research_search_lost_claim".into())
        }
    };
    let run_key = format!("{owner}:{task}");
    let row = ctx
        .client
        .query(
            "record.get",
            json!({"namespace":RUNS,"key":run_key,"user_id":owner}).as_object(),
            None,
            None,
        )
        .map_err(|error| error.code)?;
    let version = row["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or("research_search_missing_run")?;
    let record = row["value"].clone();
    if record["task_id"] != task {
        return Err("research_search_missing_run".into());
    }
    if record["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array() {
        return Ok(());
    }
    let request: BirthRequest =
        serde_json::from_value(record["checkpoint"][PLAN]["admission"].clone())
            .map_err(|_| "research_search_unverified_input".to_string())?;
    let spec = request
        .discovery
        .clone()
        .ok_or("research_search_unverified_input")?;
    if !birth::valid_request(&request) || birth::task_id(&request) != task {
        return Err("research_search_unverified_input".into());
    }
    let target = spec.target_papers as usize;

    let mut state = DiscoveryCorpusState::new(&request.direction, target as i64);
    let mut rounds: Vec<Value> = Vec::new();
    let mut statuses: Vec<Value> = Vec::new();

    for family in query_families(&request.direction) {
        current_claim()?;
        let family_name = family["family"].as_str().unwrap_or("direct").to_string();
        let query = family["query"].as_str().unwrap_or("").to_string();
        let mut hits = 0usize;
        let mut added = 0usize;
        // arXiv rounds.
        let wire = wire_terms(&query);
        let papers = arxiv_search(&wire, SEARCH_LIMIT_PER_QUERY);
        for paper in &papers {
            let hit = json!({
                "arxiv_id":paper["arxiv_id"],"title":paper["title"],"abstract":paper["summary"]
            });
            let (key, is_new) = state.accept(
                &hit,
                &json!({"depth":0,"family":family_name,"source":"arxiv"}),
            );
            if key.is_some() {
                hits += 1;
            }
            if is_new {
                added += 1;
            }
        }
        statuses.push(json!({"family":family_name,"source":"arxiv","ok":!papers.is_empty(),"hits":papers.len()}));
        // Semantic Scholar rounds (citation counts + venue coverage).
        let s2_hits = semantic_scholar_search(&query, SEARCH_LIMIT_PER_QUERY);
        for paper in &s2_hits {
            let (key, is_new) = state.accept(
                paper,
                &json!({"depth":0,"family":family_name,"source":"semantic_scholar"}),
            );
            if key.is_some() {
                hits += 1;
            }
            if is_new {
                added += 1;
            }
        }
        statuses.push(json!({"family":family_name,"source":"semantic_scholar","ok":!s2_hits.is_empty(),"hits":s2_hits.len()}));
        // OpenAlex rounds (reliable citation counts, CCF-A venues, landmark + frontier coverage).
        let oa_hits = openalex_search(&query, SEARCH_LIMIT_PER_QUERY, family_name == "direct");
        for paper in &oa_hits {
            let (key, is_new) = state.accept(
                paper,
                &json!({"depth":0,"family":family_name,"source":"openalex"}),
            );
            if key.is_some() {
                hits += 1;
            }
            if is_new {
                added += 1;
            }
        }
        statuses.push(json!({"family":family_name,"source":"openalex","ok":!oa_hits.is_empty(),"hits":oa_hits.len()}));
        rounds.push(json!({"family":family_name,"query":query,"hits":hits,"new_papers":added}));
    }

    // Citation-graph expansion from the relevance core.
    let mut graph_calls: i64 = 0;
    let graph_budget = max_citation_calls(target as i64);
    while graph_calls < graph_budget {
        current_claim()?;
        let Some(core) = state.next_graph_core() else {
            break;
        };
        graph_calls += 1;
        let core_pid = core["paper_id"].as_str().unwrap_or("").to_string();
        let s2_ref = {
            let sid = core["semantic_scholar_id"].as_str().unwrap_or("");
            if !sid.is_empty() {
                sid.to_string()
            } else {
                format!("arXiv:{}", core["arxiv_id"].as_str().unwrap_or(""))
            }
        };
        if s2_ref.ends_with(':') || s2_ref.is_empty() {
            statuses.push(json!({"graph_from":core_pid,"ok":false}));
            continue;
        }
        let graph = http_get_json(&format!(
            "https://api.semanticscholar.org/graph/v1/paper/{s2_ref}?fields=title,abstract,externalIds,citationCount,year,venue,references.title,references.abstract,references.externalIds,citations.title,citations.abstract,citations.externalIds"
        ));
        if let Some(graph) = graph {
            let depth = core["depth"].as_i64().unwrap_or(0) + 1;
            for (relation, rows) in [
                ("references", &graph["references"]),
                ("citations", &graph["citations"]),
            ] {
                let Some(rows) = rows.as_array() else {
                    continue;
                };
                for row in rows {
                    let hit = json!({
                        "arxiv_id":row["externalIds"]["ArXiv"],
                        "semantic_scholar_id":row["paperId"],
                        "doi":row["externalIds"]["DOI"],
                        "title":row["title"],"abstract":row["abstract"],
                        "citation_count":row["citationCount"],"year":row["year"],"venue":row["venue"]
                    });
                    let (key, _) = state.accept(
                        &hit,
                        &json!({"depth":depth,"parent_id":core_pid,"source":"citation_graph"}),
                    );
                    if let Some(key) = key {
                        state.add_citation_edge(&core_pid, &key, relation);
                    }
                }
            }
            statuses.push(json!({"graph_from":core_pid,"source":"semantic_scholar","ok":true}));
        } else if let Some(oa_neighbors) = openalex_citation_neighbors(&core) {
            let depth = core["depth"].as_i64().unwrap_or(0) + 1;
            for (relation, hit) in oa_neighbors {
                let (key, _) = state.accept(
                    &hit,
                    &json!({"depth":depth,"parent_id":core_pid,"source":"openalex_citation_graph"}),
                );
                if let Some(key) = key {
                    state.add_citation_edge(&core_pid, &key, relation);
                }
            }
            statuses.push(json!({"graph_from":core_pid,"source":"openalex","ok":true}));
        } else {
            statuses.push(json!({"graph_from":core_pid,"ok":false}));
        }
    }

    let stop_reason = if state.count() >= target {
        "target_reached"
    } else {
        "rounds_exhausted"
    };
    let finalized = state.finalize(rounds, statuses, graph_calls, true, stop_reason);
    let _papers = finalized["papers"]
        .as_array()
        .ok_or("research_search_unverified_discovery")?;

    // Selection: explicit seeds first, then balanced field-mastery corpus combining
    // seminal high-citation CCF-A landmarks, cutting-edge recent frontier SOTA,
    // and top relevance matches (including non-arXiv CCF-A metadata rows).
    let current_year = tofu_research::research::discovery_lit::current_utc_year();
    let selected = state.select_balanced_corpus(&request.seed_arxiv_ids, target, current_year);

    // Ingest: fetch + parse every arXiv-backed selected paper into the library;
    // retain non-arXiv CCF-A metadata records in the finalized discovery artifact for survey coverage.
    let mut ingested: Vec<String> = Vec::new();
    for paper in &selected {
        current_claim()?;
        let aid = paper["arxiv_id"].as_str().unwrap_or("").to_string();
        if aid.is_empty() {
            continue;
        }
        let title = paper["title"].as_str().unwrap_or("").to_string();
        if ingest_paper(ctx, owner, &aid, &title)? {
            ingested.push(aid);
        }
    }
    if ingested.len() < birth::MIN_HARVEST_PAPERS {
        return Err("research_search_insufficient_corpus".into());
    }

    current_claim()?;
    let body = json!({"namespace":RUNS,"key":run_key,"user_id":owner,
    "expected_version":birth::SEEDS_PROTOCOL,"worker_claim":claim.to_json(),
    "research_discovery_seeds":{
        "version":version,"seed_arxiv_ids":ingested,"rounds":finalized["rounds"]
    }});
    let identity = format!("research-search-commit:{job_id}:{}", claim.fencing_token);
    let receipt = ctx
        .client
        .command("record.put", body.as_object(), Some(&identity), None)
        .map_err(|error| error.code)?;
    if receipt["committed"] != true {
        return Err("research_search_unacknowledged_commit".into());
    }
    Ok(())
}

fn wire_terms(query: &str) -> String {
    query
        .split_whitespace()
        .take(8)
        .map(|term| format!("all:\"{}\"", term.replace('"', " ")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn semantic_scholar_search(query: &str, limit: usize) -> Vec<Value> {
    let Some(response) = http_get_json(&format!(
        "https://api.semanticscholar.org/graph/v1/paper/search?query={}&fields=title,abstract,externalIds,citationCount,year,venue&limit={limit}",
        percent_encode(query)
    )) else {
        return Vec::new();
    };
    response["data"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!({
                        "arxiv_id":row["externalIds"]["ArXiv"],
                        "semantic_scholar_id":row["paperId"],
                        "doi":row["externalIds"]["DOI"],
                        "title":row["title"],"abstract":row["abstract"],
                        "citation_count":row["citationCount"],"year":row["year"],"venue":row["venue"]
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn openalex_search(query: &str, limit: usize, include_landmarks: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let per_page = limit.min(25);
    let encoded = percent_encode(query);
    let mut urls = vec![format!(
        "https://api.openalex.org/works?search={encoded}&per-page={per_page}"
    )];
    if include_landmarks {
        urls.push(format!(
            "https://api.openalex.org/works?search={encoded}&sort=cited_by_count:desc&per-page={per_page}"
        ));
        urls.push(format!(
            "https://api.openalex.org/works?search={encoded}&filter=publication_year:2025-2026&sort=cited_by_count:desc&per-page={per_page}"
        ));
    }
    for url in urls {
        let Some(response) = http_get_json(&url) else {
            continue;
        };
        if let Some(rows) = response["results"].as_array() {
            for row in rows {
                let rec = openalex_record(row);
                let has_id = !rec["arxiv_id"].as_str().unwrap_or("").is_empty()
                    || !rec["doi"].as_str().unwrap_or("").is_empty();
                if has_id {
                    out.push(rec);
                }
            }
        }
    }
    out
}

fn openalex_citation_neighbors(core: &Value) -> Option<Vec<(&'static str, Value)>> {
    let aid = core["arxiv_id"].as_str().unwrap_or("");
    let doi = core["doi"].as_str().unwrap_or("");
    let lookup_url = if !aid.is_empty() {
        format!("https://api.openalex.org/works/https://doi.org/10.48550/arXiv.{aid}")
    } else if !doi.is_empty() {
        format!("https://api.openalex.org/works/https://doi.org/{doi}")
    } else {
        return None;
    };
    let work = http_get_json(&lookup_url)?;
    let oa_id = work["id"].as_str()?.rsplit('/').next()?;
    let mut out = Vec::new();
    if let Some(citing) = http_get_json(&format!(
        "https://api.openalex.org/works?filter=cites:{oa_id}&sort=cited_by_count:desc&per-page=15"
    )) {
        if let Some(rows) = citing["results"].as_array() {
            for row in rows {
                out.push(("citations", openalex_record(row)));
            }
        }
    }
    if let Some(refs) = work["referenced_works"].as_array() {
        let ref_ids: Vec<&str> = refs
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|u| u.rsplit('/').next())
            .take(15)
            .collect();
        if !ref_ids.is_empty() {
            let filter = ref_ids.join("|");
            if let Some(ref_resp) = http_get_json(&format!(
                "https://api.openalex.org/works?filter=openalex:{filter}&per-page=15"
            )) {
                if let Some(rows) = ref_resp["results"].as_array() {
                    for row in rows {
                        out.push(("references", openalex_record(row)));
                    }
                }
            }
        }
    }
    Some(out)
}

fn ingest_paper(
    ctx: &ServeContext,
    owner: u64,
    arxiv_id: &str,
    title: &str,
) -> Result<bool, String> {
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(std::time::Duration::from_secs(60));
    let url = format!("https://arxiv.org/pdf/{arxiv_id}");
    let response = client
        .get(&url)
        .call()
        .map_err(|_| "research_search_pdf_fetch_failed".to_string())?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_PDF_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "research_search_pdf_fetch_failed".to_string())?;
    if bytes.len() < 16 || !bytes.starts_with(b"%PDF-") {
        return Ok(false);
    }
    let full_hash = format!("{:x}", Sha256::digest(&bytes));
    let phash = full_hash[..16].to_string();
    let (pages, text) = tofu_paper::pdf_text::extract_pdf_text(&bytes);
    if text.trim().is_empty() {
        return Ok(false);
    }
    let identity = json!({"user_id":owner,"id":phash});
    let existing = ctx
        .client
        .query("paper.library.get", identity.as_object(), None, None)
        .map_err(|error| error.code)?;
    if !existing.is_null()
        && existing["parsedText"]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
    {
        return Ok(true);
    }
    let now = now_unix_ms();
    let payload = json!({
        "user_id":owner,"id":phash,"title":title,
        "pdf_url":format!("https://arxiv.org/pdf/{arxiv_id}"),
        "pdf_filename":format!("{phash}.pdf"),"paper_hash":full_hash,
        "arxiv_id":arxiv_id,"parsed_text":text,"parser_version":"native_pdf_parser",
        "qa_history":"[]","images":"[]","babel_cache":"{}",
        "page_count":pages,"folder_id":"","created_at":now,"updated_at":now
    });
    let receipt_id = format!("paper-upload:{owner}:{phash}");
    let saved = ctx
        .client
        .command(
            "paper.library.put",
            payload.as_object(),
            Some(&receipt_id),
            None,
        )
        .map_err(|error| error.code)?;
    Ok(saved["saved"] == true)
}
