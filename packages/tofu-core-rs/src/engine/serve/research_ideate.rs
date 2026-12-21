//! Resident ideation execution: one generation call plus one novelty-judge
//! call per prepared candidate, each settled against the run's durable model
//! budget journal before the next physical request is authorized.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::ProviderRequest;
use crate::engine::types::{ProviderOutcome, Role};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tofu_contracts::research_discovery::{BUDGETS, RUNS};
use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest, PLAN};
use tofu_contracts::research_ideate::{self as ideate, DispatchCommand, Transition};
use tofu_paper::research_pipeline;
use tofu_research::json_util::{decode_strict_json, StrictJsonOptions};

const GENERATE_MAX_OUTPUT_TOKENS: u64 = 8192;
const JUDGE_MAX_OUTPUT_TOKENS: u64 = 1500;
const RETRIEVAL_K: usize = 5;
const ARXIV_MAX_BYTES: usize = 1024 * 1024;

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

struct CallOutcome {
    text: String,
    usage: Value,
    finish_reason: String,
    tool_calls_empty: bool,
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
        .ok_or("research_ideate_invalid_job")?;
    if job["userId"] != owner
        || job_id != ideate::ideate_job_id(owner, task)
        || job["taskKind"] != ideate::JOB_KIND
    {
        return Err("research_ideate_invalid_job".into());
    }
    let current_claim = || -> Result<(), String> {
        if !cancel.is_cancelled()
            && verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            Ok(())
        } else {
            Err("research_ideate_lost_claim".into())
        }
    };
    let run_key = format!("{owner}:{task}");
    let lookup = |namespace: &str, key: &str| -> Result<Value, String> {
        let payload = json!({"namespace":namespace,"key":key,"user_id":owner});
        ctx.client
            .query("record.get", payload.as_object(), None, None)
            .map_err(|error| error.code)
    };
    let budget_key = format!("{owner}:{:x}", Sha256::digest(task.as_bytes()));
    let budget = lookup(BUDGETS, &budget_key)?;
    if budget["version"] != 1 {
        return Err("research_ideate_missing_budget".into());
    }
    let deadline = budget["value"]["execution_limits"]["deadline"].as_f64();

    loop {
        current_claim()?;
        let row = lookup(RUNS, &run_key)?;
        let version = row["version"]
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or("research_ideate_missing_run")?;
        let record = row["value"].clone();
        if record["task_id"] != task {
            return Err("research_ideate_missing_run".into());
        }
        let snap = ideate::snapshot(&record);
        if snap.finalized {
            return Ok(());
        }
        if snap.generation_pending || snap.pending_judge.is_some() {
            return Err("research_ideate_usage_unconfirmed".into());
        }
        let request: BirthRequest =
            serde_json::from_value(record["checkpoint"][PLAN]["admission"].clone())
                .map_err(|_| "research_ideate_unverified_input".to_string())?;
        if !birth::valid_request(&request) {
            return Err("research_ideate_unverified_input".into());
        }
        let producer = match &snap.producer_id {
            Some(producer) => producer.clone(),
            None => record["checkpoint"]["survey_map_v1"]["intent"]["nonce"]
                .as_str()
                .filter(|nonce| nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("research_ideate_unverified_input")?
                .to_owned(),
        };
        let command = |version: u64, transition: Transition| -> Result<Value, String> {
            let body = json!({"namespace":RUNS,"key":run_key,"user_id":owner,
                "expected_version":ideate::PROTOCOL,"worker_claim":claim.to_json(),
                "research_ideate":DispatchCommand{version, producer_id: producer.clone(), transition}});
            let identity = format!(
                "research-ideate:{job_id}:{}:{}",
                claim.fencing_token,
                random_hex(8)
            );
            ctx.client
                .command("record.put", body.as_object(), Some(&identity), None)
                .map_err(|error| error.code)
        };
        let expect_changed = |receipt: &Value, version: u64| -> Result<u64, String> {
            if receipt["version"].as_u64() == version.checked_add(1) && receipt["changed"] == true {
                Ok(version + 1)
            } else {
                Err("research_ideate_unacknowledged".into())
            }
        };

        // ---- Generation (runs once, before any judge) ----
        let generation_response = match &snap.generation_response {
            Some(response) => response.clone(),
            None => {
                let (candidate, _ids) =
                    tofu_contracts::research_survey_map::retained_synthesis_candidate(
                        task, &record,
                    )
                    .ok_or("research_ideate_unverified_survey")?;
                let method_matrix = candidate["gap_map"]["method_matrix"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let survey_papers: Vec<Value> = record["checkpoint"][PLAN]["inputs"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let landscape = tofu_paper::novelty_engine::extract_assumption_landscape(
                    &survey_papers,
                    &method_matrix,
                );
                let reader_context = format!(
                    "## FIELD ASSUMPTION & BENCHMARK LANDSCAPE (extracted deterministically from the surveyed corpus — target shared assumptions and blind spots)\n{}",
                    serde_json::to_string_pretty(&landscape).unwrap_or_else(|_| "{}".to_string())
                );
                let built = research_pipeline::build_ideate_generation_messages(&json!({
                    "direction":request.direction,
                    "open_gaps":candidate["gap_map"],
                    "reader_context":reader_context,
                    "lang":request.lang,
                    "n_ideas":request.n_ideas
                }))
                .map_err(|_| "research_ideate_unverified_input".to_string())?;
                let messages = typed_messages(&built["messages"])?;
                let digest = request_digest(&request.model, &built["messages"]);
                let nonce = random_hex(16);
                let estimated = estimate_messages_tokens(&messages)
                    .checked_add(GENERATE_MAX_OUTPUT_TOKENS)
                    .ok_or("research_ideate_unverified_input")?;
                current_claim()?;
                let receipt = command(
                    version,
                    Transition::ReserveGenerate(ideate::ReserveCall {
                        request_digest: digest.clone(),
                        nonce: nonce.clone(),
                        reserved_tokens: estimated,
                    }),
                )?;
                let next_version = expect_changed(&receipt, version)?;
                let ordinal = receipt["attempt_ordinal"]
                    .as_u64()
                    .ok_or("research_ideate_unacknowledged")?;
                let outcome = call_model(
                    ctx,
                    job_id,
                    cancel,
                    &request.model,
                    &messages,
                    json!({"temperature":0.2,"max_tokens":GENERATE_MAX_OUTPUT_TOKENS,"reasoning":{"thinking_enabled":false}}),
                    deadline,
                    &current_claim,
                )?;
                let parsed =
                    decode_strict_json(outcome.text.trim(), StrictJsonOptions::default()).ok();
                let usable = outcome.finish_reason == "stop"
                    && outcome.tool_calls_empty
                    && parsed.as_ref().is_some_and(|value| {
                        value["ideas"]
                            .as_array()
                            .is_some_and(|ideas| !ideas.is_empty())
                    });
                let response = if usable {
                    parsed.clone().expect("usable generation response")
                } else {
                    json!({"unusable_response":outcome.text,"finish_reason":outcome.finish_reason})
                };
                let settled = command(
                    next_version,
                    Transition::SettleGenerate(ideate::SettleCall {
                        request_digest: digest,
                        nonce,
                        attempt_ordinal: ordinal,
                        model: request.model.clone(),
                        response,
                        usage: outcome.usage,
                    }),
                )?;
                expect_changed(&settled, next_version)?;
                if !usable {
                    return Err("research_ideate_unusable_generation".into());
                }
                continue;
            }
        };
        if generation_response
            .as_object()
            .is_some_and(|object| object.contains_key("unusable_response"))
        {
            return Err("research_ideate_unusable_generation".into());
        }

        // ---- Prepare candidates deterministically from the settled call ----
        let (candidate, _ids) =
            tofu_contracts::research_survey_map::retained_synthesis_candidate(task, &record)
                .ok_or("research_ideate_unverified_survey")?;
        let gap_map = candidate["gap_map"].clone();
        let raw = research_pipeline::extract_raw_ideas_list(&json!({"parsed":generation_response}))
            .map_err(|_| "research_ideate_unverified_generation".to_string())?;
        let raw_ideas = raw["ideas"].clone();
        let prepared = research_pipeline::prepare_ideate_candidates_batch(&json!({
            "raw_result":raw_ideas,"open_gaps":gap_map,"n_ideas":request.n_ideas,
            "offered_ideas":raw_ideas.as_array().map_or(0, Vec::len)
        }))
        .map_err(|_| "research_ideate_unverified_generation".to_string())?;
        let survivors = prepared["survivors"]
            .as_array()
            .cloned()
            .ok_or("research_ideate_unverified_generation")?;
        // Cross-run portfolio: mechanisms already accepted in earlier runs
        // are rejected before judging (no model spend on duplicates).
        let known = portfolio_fingerprints(ctx, owner);
        let (survivors, portfolio_duplicates) =
            tofu_research::research::portfolio::partition_portfolio_duplicates(&survivors, &known);

        // ---- Novelty judging, one candidate per loop iteration ----
        if snap.settled_judges < survivors.len() {
            let slot = (snap.settled_judges + 1) as u8;
            let entry = &survivors[snap.settled_judges];
            let idea = entry["idea"].clone();
            let gap = entry["gap"].clone();
            let prior_set = retrieve_prior_set(ctx, owner, &record, &request, &idea, &prepared);
            let judge_value =
                research_pipeline::judge_messages(&idea, &prior_set, Some(&gap), &request.lang);
            let messages = typed_messages(&judge_value)?;
            let digest = request_digest(&request.model, &judge_value);
            let nonce = random_hex(16);
            let estimated = estimate_messages_tokens(&messages)
                .checked_add(JUDGE_MAX_OUTPUT_TOKENS)
                .ok_or("research_ideate_unverified_input")?;
            current_claim()?;
            let receipt = command(
                version,
                Transition::ReserveJudge(ideate::ReserveJudgeCall {
                    slot,
                    call: ideate::ReserveCall {
                        request_digest: digest.clone(),
                        nonce: nonce.clone(),
                        reserved_tokens: estimated,
                    },
                }),
            )?;
            let next_version = expect_changed(&receipt, version)?;
            let ordinal = receipt["attempt_ordinal"]
                .as_u64()
                .ok_or("research_ideate_unacknowledged")?;
            let outcome = call_model(
                ctx,
                job_id,
                cancel,
                &request.model,
                &messages,
                json!({"temperature":0,"max_tokens":JUDGE_MAX_OUTPUT_TOKENS,"reasoning":{"thinking_enabled":false}}),
                deadline,
                &current_claim,
            )?;
            let parsed = decode_strict_json(outcome.text.trim(), StrictJsonOptions::default()).ok();
            let scored = parsed
                .as_ref()
                .and_then(research_pipeline::score_judge_parsed);
            let usable =
                outcome.finish_reason == "stop" && outcome.tool_calls_empty && scored.is_some();
            let mut stored = if usable {
                scored.clone().expect("usable judge response")
            } else {
                json!({"unusable_response":outcome.text,"finish_reason":outcome.finish_reason})
            };
            if let Some(object) = stored.as_object_mut() {
                object.insert("prior_set".to_string(), prior_set);
            }
            let settled = command(
                next_version,
                Transition::SettleJudge(ideate::SettleJudgeCall {
                    slot,
                    settle: ideate::SettleCall {
                        request_digest: digest,
                        nonce,
                        attempt_ordinal: ordinal,
                        model: request.model.clone(),
                        response: stored,
                        usage: outcome.usage,
                    },
                }),
            )?;
            expect_changed(&settled, next_version)?;
            continue;
        }

        // ---- Finalize ----
        let state = ideate::retained_state(&record).ok_or("research_ideate_unverified_input")?;
        let mut prepared_verdicts = Vec::new();
        for (index, entry) in survivors.iter().enumerate() {
            let settlement = &state.judges[index];
            let response = &settlement
                .settlement
                .as_ref()
                .ok_or("research_ideate_unverified_input")?
                .response;
            let prior_set = response["prior_set"].clone();
            let mut verdict = if response
                .as_object()
                .is_some_and(|object| object.contains_key("unusable_response"))
            {
                Value::Null
            } else {
                let mut stripped = response.clone();
                if let Some(object) = stripped.as_object_mut() {
                    object.remove("prior_set");
                }
                stripped
            };
            // Enforce deterministic high-overlap novelty kill-switch from `novelty_engine::structural_novelty_gate`.
            let has_fatal_overlap = prior_set["overlap_warnings"]
                .as_array()
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|w| w.starts_with("HIGH OVERLAP:"))
                });
            if has_fatal_overlap {
                if let Some(obj) = verdict.as_object_mut() {
                    let current_nov = obj["novelty"].as_f64().unwrap_or(5.0);
                    if current_nov > 2.0 {
                        obj.insert("novelty".to_string(), json!(2.0));
                    }
                    obj.insert("structural_overlap_killed".to_string(), json!(true));
                }
            }
            prepared_verdicts.push(json!({
                "raw_index":entry["raw_index"],"idea":entry["idea"],"gap":entry["gap"],
                "prior_set":prior_set,"verdict":verdict,"prior_art_dropped":0
            }));
        }
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut total_tokens = 0u64;
        let mut calls = 0u64;
        let mut accumulate = |usage: &Value| {
            prompt_tokens += usage["prompt_tokens"].as_u64().unwrap_or(0);
            completion_tokens += usage["completion_tokens"].as_u64().unwrap_or(0);
            total_tokens += usage["total_tokens"].as_u64().unwrap_or(0);
            calls += 1;
        };
        if let Some(settled) = state
            .generation
            .as_ref()
            .and_then(|slot| slot.settlement.as_ref())
        {
            accumulate(&settled.usage);
        }
        for judge in &state.judges {
            if let Some(settled) = &judge.settlement {
                accumulate(&settled.usage);
            }
        }
        let mut rejected_indexed = prepared["rejected_indexed"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        rejected_indexed.extend(portfolio_duplicates);
        let mut artifact = research_pipeline::settle_ideate_verdicts(&json!({
            "direction":request.direction,"lang":request.lang,"threshold":4.0,
            "raw_count":prepared["raw_count"],"truncated_ideas":prepared["truncated_ideas"],
            "overflow_audit":prepared["overflow_audit"],"rejected_indexed":rejected_indexed,
            "prepared_verdicts":prepared_verdicts,"usage":{}
        }))
        .map_err(|_| "research_ideate_unverified_generation".to_string())?;
        if let Some(object) = artifact.as_object_mut() {
            object.insert(
                "usage".to_string(),
                json!({"prompt_tokens":prompt_tokens,"completion_tokens":completion_tokens,
                       "total_tokens":total_tokens,"calls":calls}),
            );
        }
        let receipt = command(
            version,
            Transition::Finalize(ideate::FinalizeCall {
                ideate_artifact: artifact.clone(),
            }),
        )?;
        expect_changed(&receipt, version)?;
        write_portfolio_rows(ctx, owner, task, &request.direction, &artifact)?;
    }
}

fn portfolio_fingerprints(ctx: &ServeContext, owner: u64) -> HashSet<String> {
    let payload = json!({
        "namespace":tofu_research::research::portfolio::PORTFOLIO_NAMESPACE,
        "user_id":owner,"prefix":format!("{owner}:"),"limit":512
    });
    let Ok(raw) = ctx
        .client
        .query("record.list", payload.as_object(), None, None)
    else {
        return HashSet::new();
    };
    let rows = raw
        .as_array()
        .cloned()
        .or_else(|| {
            raw["records"]
                .as_array()
                .cloned()
                .or_else(|| raw["items"].as_array().cloned())
        })
        .unwrap_or_default();
    let values: Vec<Value> = rows.iter().map(|row| row["value"].clone()).collect();
    tofu_research::research::portfolio::active_fingerprints(&values)
}

fn write_portfolio_rows(
    ctx: &ServeContext,
    owner: u64,
    task: &str,
    direction: &str,
    artifact: &Value,
) -> Result<(), String> {
    let Some(accepted) = artifact["accepted"].as_array() else {
        return Ok(());
    };
    for idea in accepted {
        let mut with_direction = idea.clone();
        if let Some(object) = with_direction.as_object_mut() {
            object
                .entry("direction".to_string())
                .or_insert_with(|| Value::String(direction.to_string()));
        }
        let Some(row) = tofu_research::research::portfolio::portfolio_row(
            owner,
            task,
            &with_direction,
            now_unix_ms(),
        ) else {
            continue;
        };
        let fingerprint = row["fingerprint"].as_str().unwrap_or("").to_string();
        let key = tofu_research::research::portfolio::portfolio_key(owner, &fingerprint);
        let lookup = json!({
            "namespace":tofu_research::research::portfolio::PORTFOLIO_NAMESPACE,
            "key":key,"user_id":owner
        });
        let existing = ctx
            .client
            .query("record.get", lookup.as_object(), None, None)
            .map_err(|error| error.code)?;
        let expected_version = if existing.is_null() {
            0
        } else {
            existing["version"].as_u64().unwrap_or(0)
        };
        let payload = json!({
            "namespace":tofu_research::research::portfolio::PORTFOLIO_NAMESPACE,
            "key":key,"user_id":owner,"value":row,"expected_version":expected_version
        });
        let short_task = job_task(task);
        let identity = format!("research-ideate-portfolio:{short_task}:{fingerprint}");
        ctx.client
            .command("record.put", payload.as_object(), Some(&identity), None)
            .map_err(|error| error.code)?;
    }
    Ok(())
}

fn job_task(task: &str) -> String {
    task.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(48)
        .collect()
}

fn typed_messages(value: &Value) -> Result<Vec<Message>, String> {
    let messages = value.as_array().ok_or("research_ideate_unverified_input")?;
    messages
        .iter()
        .map(|message| {
            let role = match message["role"].as_str() {
                Some("system") => Role::System,
                Some("user") => Role::User,
                _ => return Err("research_ideate_unverified_input".to_string()),
            };
            let content = message["content"]
                .as_str()
                .ok_or("research_ideate_unverified_input".to_string())?;
            Ok(Message::text(role, content))
        })
        .collect()
}

fn request_digest(model: &str, messages: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(birth::sorted_bytes(json!([model, messages])))
    )
}

fn call_model(
    ctx: &ServeContext,
    job_id: &str,
    cancel: &CancelToken,
    model: &str,
    messages: &[Message],
    configuration: Value,
    deadline: Option<f64>,
    current_claim: &dyn Fn() -> Result<(), String>,
) -> Result<CallOutcome, String> {
    let mut provider = build_provider_from_config(
        ctx,
        configuration
            .as_object()
            .expect("ideate model configuration"),
        model,
        None,
        job_id,
        job_id,
    )
    .map_err(|_| "research_ideate_provider_unavailable".to_string())?;
    let target = provider
        .routes
        .get_mut(model)
        .ok_or("research_ideate_provider_unavailable")?;
    if !target
        .first()
        .is_some_and(|route| route.protocol == Protocol::OpenAi)
    {
        return Err("research_ideate_unverified_provider_usage".into());
    }
    target.truncate(1);
    current_claim()?;
    if deadline.is_some_and(|deadline| now_unix_ms() as f64 / 1000.0 >= deadline) {
        return Err("research_ideate_deadline_elapsed".into());
    }
    let request = ProviderRequest::new(model.to_owned(), messages.to_vec(), 1, true);
    let outcome = provider.stream_metered_chat_once(&request, cancel);
    let ProviderOutcome::Completed {
        text,
        mut usage,
        finish_reason,
        tool_calls,
        ..
    } = outcome
    else {
        return Err("research_ideate_usage_unconfirmed".into());
    };
    let input = usage["prompt_tokens"]
        .as_u64()
        .ok_or("research_ideate_usage_unconfirmed")?;
    let output = usage["completion_tokens"]
        .as_u64()
        .ok_or("research_ideate_usage_unconfirmed")?;
    let total = usage["total_tokens"]
        .as_u64()
        .ok_or("research_ideate_usage_unconfirmed")?;
    if input.checked_add(output) != Some(total) {
        return Err("research_ideate_usage_unconfirmed".into());
    }
    usage["calls"] = json!(1);
    Ok(CallOutcome {
        text,
        usage,
        finish_reason,
        tool_calls_empty: tool_calls.is_empty(),
    })
}

/// Execute the novelty retrieval ladder against the arXiv API and finalize
/// the prior set exactly as the pure planners specify, then enrich it:
/// method-section excerpts for in-corpus neighbours (from their pinned
/// parsed text) and citation-graph neighbours from Semantic Scholar, so the
/// judge compares mechanisms against the closest work rather than titles.
fn retrieve_prior_set(
    ctx: &ServeContext,
    owner: u64,
    record: &Value,
    _request: &BirthRequest,
    idea: &Value,
    prepared: &Value,
) -> Value {
    let ladder = research_pipeline::plan_novelty_retrieval_ladder(&json!({
        "idea":idea,"k":RETRIEVAL_K,"batch_terms":prepared["batch_terms"],
        "excluded_ids":prepared["excluded_ids"]
    }));
    let ladder = match ladder {
        Ok(ladder) => ladder,
        Err(_) => {
            return json!({"retrieved":[],"retrieved_ids":[],"cross_domain_inspiration":[],
                "self_reported_ids":[],"retrieval_query":"","query_source":"fallback",
                "query_mode":"all","novelty_basis":"none"});
        }
    };
    let excluded: HashSet<String> = prepared["excluded_ids"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut rung_results = Vec::new();
    if let Some(attempts) = ladder["attempts"].as_array() {
        for attempt in attempts {
            let wire_query = build_wire_query(attempt);
            let papers = arxiv_search(&wire_query, RETRIEVAL_K);
            let has_kept = papers.iter().any(|paper| {
                paper["arxiv_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && !excluded.contains(id))
            });
            rung_results.push(json!({
                "mode":attempt["mode"],"wire_query":wire_query,"papers":papers
            }));
            if has_kept {
                break;
            }
        }
    }
    let finalized = research_pipeline::finalize_novelty_prior_set(&json!({
        "idea":idea,"rung_results":rung_results,"excluded_ids":prepared["excluded_ids"],
        "k":RETRIEVAL_K,"query_source":ladder["query_source"]
    }));
    let mut prior_set = match finalized {
        Ok(prior_set) => prior_set,
        Err(_) => {
            return json!({"retrieved":[],"retrieved_ids":[],"cross_domain_inspiration":[],
                "self_reported_ids":[],"retrieval_query":"","query_source":"fallback",
                "query_mode":"all","novelty_basis":"none"});
        }
    };
    enrich_prior_set(ctx, owner, record, idea, prepared, &mut prior_set);
    prior_set
}

pub(super) fn http_get_json(url: &str) -> Option<Value> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    let response = agent.get(url).call().ok()?;
    use std::io::Read;
    let mut body = String::new();
    response
        .into_reader()
        .take(ARXIV_MAX_BYTES as u64)
        .read_to_string(&mut body)
        .ok()?;
    serde_json::from_str(&body).ok()
}

fn enrich_prior_set(
    ctx: &ServeContext,
    owner: u64,
    record: &Value,
    idea: &Value,
    prepared: &Value,
    prior_set: &mut Value,
) {
    let Some(retrieved) = prior_set["retrieved"].as_array_mut() else {
        return;
    };
    let excluded: HashSet<String> = prepared["excluded_ids"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut present: HashSet<String> = retrieved
        .iter()
        .filter_map(|row| row["arxiv_id"].as_str().map(str::to_owned))
        .collect();

    // In-corpus neighbours: attach a method-section excerpt from the pinned
    // parsed text so judging is mechanism-level, not abstract-level.
    let pins: Vec<(String, String)> = record["checkpoint"][PLAN]["inputs"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some((
                        row["arxivId"].as_str()?.to_owned(),
                        row["paperId"].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    for row in retrieved.iter_mut() {
        let Some(aid) = row["arxiv_id"].as_str().map(str::to_owned) else {
            continue;
        };
        let Some((_, paper_id)) = pins.iter().find(|(seed, _)| seed == &aid) else {
            continue;
        };
        let lookup = json!({"user_id":owner,"id":paper_id});
        if let Ok(detail) = ctx
            .client
            .query("paper.library.reader", lookup.as_object(), None, None)
        {
            if let Some(text) = detail["parsedText"].as_str() {
                let method = research_pipeline::method_excerpt(text, 1500);
                row["method_excerpt"] = json!(method);
                let limits = research_pipeline::limitations_excerpt(text, 900);
                if !limits.is_empty() {
                    row["limitations_excerpt"] = json!(limits);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_addition(
        additions: &mut Vec<Value>,
        present: &mut HashSet<String>,
        excluded: &HashSet<String>,
        aid: String,
        title: &str,
        summary: &str,
        venue: Option<&str>,
        year: Option<i64>,
        citation_count: Option<i64>,
    ) -> bool {
        let dedup_key = if !aid.is_empty() {
            if excluded.contains(&aid) {
                return false;
            }
            aid.clone()
        } else {
            let norm = title.trim().to_lowercase();
            if norm.is_empty() {
                return false;
            }
            format!("title:{norm}")
        };
        if !present.insert(dedup_key) {
            return false;
        }
        let mut obj = json!({
            "arxiv_id": aid,
            "title": title,
            "summary": summary,
            "method_excerpt": ""
        });
        if let Some(v) = venue.filter(|s| !s.trim().is_empty()) {
            obj["venue"] = json!(v);
        }
        if let Some(y) = year {
            obj["year"] = json!(y);
        }
        if let Some(c) = citation_count {
            obj["citation_count"] = json!(c);
        }
        additions.push(obj);
        true
    }

    let mut additions: Vec<Value> = Vec::new();
    let mut added_count = 0usize;
    const MAX_ENRICH_ADDITIONS: usize = 8;

    // 1) Adversarial killer queries supplied by the candidate (hit both arXiv and OpenAlex).
    if let Some(adv_queries) = idea["adversarial_queries"].as_array() {
        for q_val in adv_queries.iter().take(3) {
            if added_count >= MAX_ENRICH_ADDITIONS {
                break;
            }
            let Some(raw_q) = q_val.as_str() else {
                continue;
            };
            let cleaned = research_pipeline::sanitize_retrieval_query(Some(raw_q), 120);
            if cleaned.split_whitespace().count() < 2 {
                continue;
            }
            let wire = cleaned
                .split_whitespace()
                .take(6)
                .map(|t| format!("all:\"{}\"", t.replace('"', " ")))
                .collect::<Vec<_>>()
                .join(" AND ");
            for paper in arxiv_search(&wire, 3) {
                if added_count >= MAX_ENRICH_ADDITIONS {
                    break;
                }
                let aid = paper["arxiv_id"].as_str().unwrap_or("").to_string();
                if push_addition(
                    &mut additions,
                    &mut present,
                    &excluded,
                    aid,
                    paper["title"].as_str().unwrap_or(""),
                    paper["summary"].as_str().unwrap_or(""),
                    None,
                    None,
                    None,
                ) {
                    added_count += 1;
                }
            }
            for paper in super::research_discovery_search::openalex_search(&cleaned, 3, false) {
                if added_count >= MAX_ENRICH_ADDITIONS {
                    break;
                }
                let aid = paper["arxiv_id"].as_str().unwrap_or("").to_string();
                if push_addition(
                    &mut additions,
                    &mut present,
                    &excluded,
                    aid,
                    paper["title"].as_str().unwrap_or(""),
                    paper["abstract"].as_str().unwrap_or(""),
                    paper["venue"].as_str(),
                    paper["year"].as_i64(),
                    paper["citation_count"].as_i64(),
                ) {
                    added_count += 1;
                }
            }
        }
    }

    // 2) Citation-graph neighbours of the closest retrieved paper (references
    // and citations), which keyword retrieval systematically misses.
    let anchor = retrieved
        .first()
        .and_then(|row| row["arxiv_id"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(anchor) = anchor {
        if added_count < MAX_ENRICH_ADDITIONS {
            if let Some(graph) = http_get_json(&format!(
                "https://api.semanticscholar.org/graph/v1/paper/arXiv:{anchor}?fields=title,abstract,externalIds,venue,year,citationCount,references.title,references.abstract,references.externalIds,references.venue,references.year,references.citationCount,citations.title,citations.abstract,citations.externalIds,citations.venue,citations.year,citations.citationCount"
            )) {
                for key in ["references", "citations"] {
                    if let Some(rows) = graph[key].as_array() {
                        for row in rows {
                            let aid = row["externalIds"]["ArXiv"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            if push_addition(
                                &mut additions,
                                &mut present,
                                &excluded,
                                aid,
                                row["title"].as_str().unwrap_or(""),
                                row["abstract"].as_str().unwrap_or(""),
                                row["venue"].as_str(),
                                row["year"].as_i64(),
                                row["citationCount"].as_i64(),
                            ) {
                                added_count += 1;
                            }
                            if added_count >= MAX_ENRICH_ADDITIONS {
                                break;
                            }
                        }
                    }
                    if added_count >= MAX_ENRICH_ADDITIONS {
                        break;
                    }
                }
            }
        }
    }

    // 3) OpenAlex + Semantic Scholar keyword search补漏 (non-arXiv-first index & venue/citation metadata).
    if added_count < MAX_ENRICH_ADDITIONS {
        let (terms, _) = research_pipeline::build_retrieval_query(idea);
        if !terms.is_empty() {
            for paper in super::research_discovery_search::openalex_search(&terms, 5, true) {
                if added_count >= MAX_ENRICH_ADDITIONS {
                    break;
                }
                let aid = paper["arxiv_id"].as_str().unwrap_or("").to_string();
                if push_addition(
                    &mut additions,
                    &mut present,
                    &excluded,
                    aid,
                    paper["title"].as_str().unwrap_or(""),
                    paper["abstract"].as_str().unwrap_or(""),
                    paper["venue"].as_str(),
                    paper["year"].as_i64(),
                    paper["citation_count"].as_i64(),
                ) {
                    added_count += 1;
                }
            }
            if added_count < MAX_ENRICH_ADDITIONS {
                if let Some(search) = http_get_json(&format!(
                    "https://api.semanticscholar.org/graph/v1/paper/search?query={}&fields=title,abstract,externalIds,venue,year,citationCount&limit=5",
                    percent_encode(&terms)
                )) {
                    if let Some(rows) = search["data"].as_array() {
                        for row in rows {
                            let aid = row["externalIds"]["ArXiv"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            if push_addition(
                                &mut additions,
                                &mut present,
                                &excluded,
                                aid,
                                row["title"].as_str().unwrap_or(""),
                                row["abstract"].as_str().unwrap_or(""),
                                row["venue"].as_str(),
                                row["year"].as_i64(),
                                row["citationCount"].as_i64(),
                            ) {
                                added_count += 1;
                            }
                            if added_count >= MAX_ENRICH_ADDITIONS {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if !additions.is_empty() {
        let new_ids: Vec<Value> = additions
            .iter()
            .filter_map(|row| {
                row["arxiv_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| json!(s))
            })
            .collect();
        retrieved.extend(additions);
        if let Some(ids) = prior_set["retrieved_ids"].as_array_mut() {
            ids.extend(new_ids);
        }
        if prior_set["novelty_basis"] == "none" {
            prior_set["novelty_basis"] = json!("retrieved");
        }
    }

    // 4) Zero-LLM deterministic lexical overlap audit against retrieved neighbors.
    let retrieved_snapshot = prior_set["retrieved"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !retrieved_snapshot.is_empty() {
        let empty_gaps = HashSet::new();
        let gate = tofu_paper::novelty_engine::structural_novelty_gate(
            idea,
            &empty_gaps,
            &retrieved_snapshot,
        );
        let mut overlap_warnings: Vec<String> = Vec::new();
        if let Some(arr) = gate["warnings"].as_array() {
            for w in arr {
                if let Some(s) = w.as_str() {
                    overlap_warnings.push(s.to_string());
                }
            }
        }
        if let Some(arr) = gate["errors"].as_array() {
            for e in arr {
                if let Some(s) = e.as_str() {
                    if s.contains("overlap") {
                        overlap_warnings.push(format!("HIGH OVERLAP: {s}"));
                    }
                }
            }
        }
        if !overlap_warnings.is_empty() {
            prior_set["overlap_warnings"] = json!(overlap_warnings);
        }
        if !gate["closest_corpus_paper"].is_null() {
            prior_set["closest_lexical_neighbor"] = gate["closest_corpus_paper"].clone();
        }
    }
}

fn build_wire_query(attempt: &Value) -> String {
    let terms = |key: &str| -> Vec<String> {
        attempt[key]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(|term| term.replace('"', " "))
                    .filter(|term| !term.trim().is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    let identity = terms("identity_terms");
    let domain = terms("domain_terms");
    let field = attempt["field"].as_str().unwrap_or("all");
    let quoted = |terms: &[String]| -> String {
        terms
            .iter()
            .map(|term| format!("{field}:\"{term}\""))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let mut parts = Vec::new();
    if !identity.is_empty() {
        parts.push(quoted(&identity));
    }
    if !domain.is_empty() {
        // Domain legs search the abstract for fielded attempts, everything
        // for the flat attempt (field is already "all" there).
        let domain_field = if field == "all" { "all" } else { "abs" };
        parts.push(
            domain
                .iter()
                .map(|term| format!("{domain_field}:\"{term}\""))
                .collect::<Vec<_>>()
                .join(" AND "),
        );
    }
    if parts.is_empty() {
        "all:\"\"".to_string()
    } else {
        parts.join(" AND ")
    }
}

pub(super) fn arxiv_search(wire_query: &str, limit: usize) -> Vec<Value> {
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={}&start=0&max_results={limit}&sortBy=relevance",
        percent_encode(wire_query)
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    let response = match agent.get(&url).call() {
        Ok(response) => response,
        Err(_) => return Vec::new(),
    };
    use std::io::Read;
    let mut body = String::new();
    let _ = response
        .into_reader()
        .take(ARXIV_MAX_BYTES as u64)
        .read_to_string(&mut body);
    parse_atom(&body)
}

pub(super) fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn atom_tag(segment: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = segment.find(&open)? + open.len();
    let end = segment[start..].find(&close)? + start;
    Some(
        segment[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

pub(super) fn parse_atom(body: &str) -> Vec<Value> {
    let mut papers = Vec::new();
    for segment in body.split("<entry>").skip(1) {
        let Some(raw_id) = atom_tag(segment, "id") else {
            continue;
        };
        let arxiv_id = raw_id
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('v')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if arxiv_id.is_empty() {
            continue;
        }
        let title = atom_tag(segment, "title").unwrap_or_default();
        let summary = atom_tag(segment, "summary").unwrap_or_default();
        papers.push(json!({"arxiv_id":arxiv_id,"title":title,"summary":summary}));
    }
    papers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_atom_extracts_ids_titles_summaries() {
        let body = "<feed><entry><id>http://arxiv.org/abs/2401.00001v2</id><title>First  Paper</title><summary>Abstract   one</summary></entry><entry><id>http://arxiv.org/abs/2402.00002v1</id><title>Second</title><summary>Abstract two</summary></entry></feed>";
        let papers = parse_atom(body);
        assert_eq!(papers.len(), 2);
        assert_eq!(papers[0]["arxiv_id"], "2401.00001");
        assert_eq!(papers[0]["title"], "First Paper");
        assert_eq!(papers[1]["summary"], "Abstract two");
    }

    #[test]
    fn wire_query_fielded_ladder() {
        let attempt = json!({
            "identity_terms":["cache"],"domain_terms":["compression"],
            "field":"ti","mode":"fielded_t1"
        });
        assert_eq!(
            build_wire_query(&attempt),
            "ti:\"cache\" AND abs:\"compression\""
        );
        let flat = json!({
            "identity_terms":["cache","eviction"],"domain_terms":null,
            "field":"all","mode":"all"
        });
        assert_eq!(
            build_wire_query(&flat),
            "all:\"cache\" AND all:\"eviction\""
        );
    }
}
