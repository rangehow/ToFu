//! Execute a verified Survey phase under one durable model intent. The raw
//! response is settled even when it cannot support a scientific result.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::ProviderRequest;
use crate::engine::types::{ProviderOutcome, Role};
use tofu_contracts::research_discovery::{BUDGETS, RUNS};
use tofu_contracts::research_discovery_birth::{sorted_bytes, PLAN};
use tofu_contracts::research_survey_map::{
    self as map, Command, Intent, Phase, Settlement, State, Transition,
};
use tofu_paper::research_pipeline::{
    experiments_excerpt, limitations_excerpt, method_excerpt, survey_working_set,
    PAPER_FANIN_MAX_TEXT_CHARS, PAPER_SURVEY_CONTEXT_CHARS,
};
use tofu_research::json_util::{decode_strict_json, StrictJsonOptions};
use tofu_research::research::survey;

// Retained Survey transport policy: a single physical request, with 4,000
// output tokens and temperature 0.1 for the bounded hierarchy prompts.
const SURVEY_PHASE_MAX_OUTPUT_TOKENS: u64 = 4_000;

pub(super) fn execute(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) {
    let (cancel, _shutdown_guard) = ctx.linked_shutdown_cancel();
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        job_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    let (status, error) = match run(ctx, job, job_id, claim, &cancel) {
        Ok(()) => ("succeeded", json!({})),
        Err(code) => ("failed", json!({"code":code})),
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
        .ok_or("research_survey_invalid_job")?;
    let phase = match job["taskKind"].as_str() {
        Some(map::JOB_KIND) => Phase::Map,
        Some(map::MAP_BATCH_JOB) => Phase::MapBatch(
            job["payload"]["surveyBatchOrdinal"]
                .as_u64()
                .filter(|ordinal| *ordinal >= 2)
                .ok_or("research_survey_invalid_job")?,
        ),
        Some(map::REDUCE_JOB) => Phase::Reduce(
            job["payload"]["surveyReduceOrdinal"]
                .as_u64()
                .filter(|ordinal| *ordinal >= 3)
                .ok_or("research_survey_invalid_job")?,
        ),
        Some(map::REDUCE_GROUP_JOB) => Phase::ReduceGroup {
            ordinal: job["payload"]["surveyReduceOrdinal"]
                .as_u64()
                .filter(|ordinal| *ordinal >= 4)
                .ok_or("research_survey_invalid_job")?,
            group: job["payload"]["surveyReduceGroup"]
                .as_u64()
                .filter(|group| *group >= 2)
                .ok_or("research_survey_invalid_job")?,
        },
        Some(map::SYNTHESIS_JOB) => Phase::Synthesis,
        Some(map::MULTI_SYNTHESIS_JOB) => Phase::MultiSynthesis(
            job["payload"]["surveySynthesisOrdinal"]
                .as_u64()
                .filter(|ordinal| *ordinal >= 3)
                .ok_or("research_survey_invalid_job")?,
        ),
        _ => return Err("research_survey_invalid_job".into()),
    };
    if job["userId"] != owner || phase.job_id(owner, task) != job_id {
        return Err("research_survey_invalid_job".into());
    }
    let current_claim = || -> Result<(), String> {
        if !cancel.is_cancelled()
            && verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            Ok(())
        } else {
            Err("research_survey_lost_claim".into())
        }
    };
    current_claim()?;
    let lookup = |namespace, key: &str| {
        let request = json!({"namespace":namespace,"key":key,"user_id":owner});
        ctx.client
            .query("record.get", request.as_object(), None, None)
            .map_err(|error| error.code)
    };
    let key = format!("{owner}:{task}");
    let row = lookup(RUNS, &key)?;
    let version = row["version"]
        .as_u64()
        .ok_or("research_survey_missing_run")?;
    let run = &row["value"];
    let request = map::admission(task, run).ok_or("research_survey_unverified_harvest")?;
    if !phase.retained(run).is_null() {
        let state: State = serde_json::from_value(phase.retained(run).clone())
            .map_err(|_| "research_survey_unverified_map")?;
        return match state.settlement {
            Some(settlement) if settlement.response[phase.response_key()].is_object() => Ok(()),
            Some(_) => Err("research_survey_unusable_response".into()),
            None => Err("research_survey_usage_unconfirmed".into()),
        };
    }
    let plan = &run["checkpoint"][PLAN];
    let mut input = match phase {
        Phase::Map | Phase::MapBatch(_) => prepare_map(ctx, run, &request, phase, current_claim)?,
        Phase::Reduce(_) => prepare_reduce(task, run, &request, phase, 1)?,
        Phase::ReduceGroup { group, .. } => prepare_reduce(task, run, &request, phase, group)?,
        Phase::Synthesis => prepare_synthesis(task, run, &request)?,
        Phase::MultiSynthesis(ordinal) => prepare_multi_synthesis(task, run, &request, ordinal)?,
    };
    let identity = json!([
        survey::SURVEY_VERSION,
        owner,
        task,
        &request.model,
        &request.lang,
        plan["inputs_sha256"]
    ]);
    let prompt = prepare_prompt(
        ctx,
        run,
        &request,
        phase,
        &identity,
        &mut input,
        current_claim,
    )?;
    let messages = vec![
        Message::text(
            Role::System,
            prompt["system"]
                .as_str()
                .ok_or("research_survey_unverified_map")?,
        ),
        Message::text(
            Role::User,
            prompt["body"]
                .as_str()
                .ok_or("research_survey_unverified_map")?,
        ),
    ];
    let config = json!({"temperature":0.1,"max_tokens":SURVEY_PHASE_MAX_OUTPUT_TOKENS,"reasoning":{"thinking_enabled":false}});
    let mut provider = build_provider_from_config(
        ctx,
        config
            .as_object()
            .ok_or("research_survey_provider_unavailable")?,
        &request.model,
        None,
        job_id,
        job_id,
    )
    .map_err(|_| "research_survey_provider_unavailable")?;
    let target = provider
        .routes
        .get_mut(&request.model)
        .ok_or("research_survey_provider_unavailable")?;
    if !target
        .first()
        .is_some_and(|route| route.protocol == Protocol::OpenAi)
    {
        return Err("research_survey_unverified_provider_usage".into());
    }
    target.truncate(1);
    let deadline = lookup(
        BUDGETS,
        &format!("{owner}:{:x}", Sha256::digest(task.as_bytes())),
    )?["value"]["execution_limits"]["deadline"]
        .as_f64();
    let command = |version, transition, action| {
        let body = json!({"namespace":RUNS,"key":key,"user_id":owner,
            "expected_version":map::PROTOCOL,"worker_claim":claim.to_json(),
            "research_survey_map":Command { version, transition }});
        let identity = format!("{}:{job_id}:{action}:{}", phase.kind(), claim.fencing_token);
        ctx.client
            .command("record.put", body.as_object(), Some(&identity), None)
            .map_err(|error| error.code)
    };
    let intent = Intent {
        request_sha256: prompt["key"]
            .as_str()
            .ok_or("research_survey_unverified_map")?
            .to_owned(),
        paper_ids: input.paper_ids,
        evidence_sha256: input.evidence_sha256,
        nonce: random_hex(16),
        reserved_tokens: estimate_messages_tokens(&messages)
            .checked_add(SURVEY_PHASE_MAX_OUTPUT_TOKENS)
            .ok_or("research_survey_invalid_reservation")?,
    };
    current_claim()?;
    let reserve = match phase {
        Phase::Map => Transition::Reserve(intent.clone()),
        Phase::MapBatch(ordinal) => Transition::ReserveMapBatch {
            ordinal,
            intent: intent.clone(),
        },
        Phase::Reduce(ordinal) => Transition::ReserveReduce {
            ordinal,
            intent: intent.clone(),
        },
        Phase::ReduceGroup { ordinal, group } => Transition::ReserveReduceGroup {
            ordinal,
            group,
            intent: intent.clone(),
        },
        Phase::Synthesis => Transition::ReserveSynthesis(intent.clone()),
        Phase::MultiSynthesis(ordinal) => Transition::ReserveMultiSynthesis {
            ordinal,
            intent: intent.clone(),
        },
    };
    let receipt = command(version, reserve, "reserve")?;
    let expected_version = version
        .checked_add(1)
        .ok_or("research_survey_unacknowledged_intent")?;
    if receipt["version"] != expected_version
        || receipt["attempt_ordinal"] != phase.ordinal()
        || receipt["changed"] != true
    {
        return Err("research_survey_unacknowledged_intent".into());
    }
    current_claim()?;
    if deadline.is_some_and(|deadline| now_unix_ms() as f64 / 1000.0 >= deadline) {
        return Err("research_survey_deadline_elapsed".into());
    }
    let outcome = provider.stream_metered_chat_once(
        &ProviderRequest::new(
            request.model.clone(),
            messages,
            phase.ordinal().try_into().expect("Survey ordinal"),
            true,
        ),
        cancel,
    );
    let ProviderOutcome::Completed {
        text,
        mut usage,
        finish_reason,
        tool_calls,
        ..
    } = outcome
    else {
        return Err("research_survey_usage_unconfirmed".into());
    };
    let metered = usage["prompt_tokens"]
        .as_u64()
        .zip(usage["completion_tokens"].as_u64())
        .and_then(|(input, output)| input.checked_add(output))
        .is_some_and(|total| usage["total_tokens"] == total);
    if !metered {
        return Err("research_survey_usage_unconfirmed".into());
    }
    usage["calls"] = json!(1);
    let processed = if finish_reason == "stop" && tool_calls.is_empty() {
        decode_strict_json(text.trim(), StrictJsonOptions::default())
            .ok()
            .and_then(|parsed| input.reply.normalize(&parsed, &request.lang))
    } else {
        None
    };
    let usable = processed.is_some();
    let settlement = Settlement {
        request_sha256: intent.request_sha256,
        nonce: intent.nonce,
        model: request.model,
        usage,
        response: json!({(phase.response_key()):processed,"text":text,"finish_reason":finish_reason}),
    };
    let settle = match phase {
        Phase::Map => Transition::Settle(settlement),
        Phase::MapBatch(ordinal) => Transition::SettleMapBatch {
            ordinal,
            settlement,
        },
        Phase::Reduce(ordinal) => Transition::SettleReduce {
            ordinal,
            settlement,
        },
        Phase::ReduceGroup { ordinal, group } => Transition::SettleReduceGroup {
            ordinal,
            group,
            settlement,
        },
        Phase::Synthesis => Transition::SettleSynthesis(settlement),
        Phase::MultiSynthesis(ordinal) => Transition::SettleMultiSynthesis {
            ordinal,
            settlement,
        },
    };
    let receipt = command(expected_version, settle, "settle")?;
    if receipt["attempt_ordinal"] != phase.ordinal() || receipt["changed"] != true {
        return Err("research_survey_unacknowledged_settlement".into());
    }
    usable
        .then_some(())
        .ok_or_else(|| "research_survey_unusable_response".into())
}

struct SurveyInput {
    paper_ids: Vec<String>,
    evidence_sha256: String,
    payload: Value,
    reply: SurveyReply,
}

enum SurveyReply {
    Reduce {
        group: Vec<Value>,
    },
    Map {
        papers: Vec<Value>,
    },
    Synthesis {
        summaries: Vec<Value>,
        matrix: Vec<Value>,
        evidence: Option<survey::VerifiedEvidenceCards>,
    },
}

impl SurveyReply {
    fn normalize(&self, parsed: &Value, lang: &str) -> Option<Value> {
        match self {
            Self::Map { papers } => {
                let usable = ["summary", "support", "counterevidence"]
                    .iter()
                    .all(|field| {
                        parsed[*field]
                            .as_str()
                            .is_some_and(|value| !value.trim().is_empty())
                    })
                    && parsed["method_matrix"].is_array();
                usable
                    .then(|| survey::map_summary(papers, parsed).ok())
                    .flatten()
            }
            Self::Reduce { group } => ["summary", "support", "counterevidence"]
                .iter()
                .all(|field| {
                    parsed[*field]
                        .as_str()
                        .is_some_and(|value| !value.trim().is_empty())
                })
                .then(|| survey::reduce_summary(group, parsed)),
            Self::Synthesis {
                summaries,
                matrix,
                evidence,
            } => {
                let text = parsed["survey_md"].as_str()?;
                if text.trim().is_empty() || !parsed["gap_map"]["open_gaps"].is_array() {
                    return None;
                }
                let (survey_md, gap_map) =
                    survey::finalize_for_language(parsed, matrix, summaries, lang);
                let bound_refs = evidence
                    .as_ref()
                    .map(|cards| cards.bind_gap_refs(parsed))
                    .unwrap_or_default();
                Some(
                    json!({"survey_md":survey_md,"gap_map":gap_map,"gap_evidence_verified":false,
                    "bound_evidence_refs":bound_refs}),
                )
            }
        }
    }
}

fn prepare_map(
    ctx: &ServeContext,
    run: &Value,
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
    phase: Phase,
    current_claim: impl Fn() -> Result<(), String>,
) -> Result<SurveyInput, String> {
    let pins = run["checkpoint"][PLAN]["inputs"]
        .as_array()
        .ok_or("research_survey_unverified_harvest")?;
    let mut prepared = Vec::with_capacity(pins.len());
    let mut section_digests = serde_json::Map::new();
    for pin in pins {
        current_claim()?;
        let source = frozen_survey_source(ctx, pin)?;
        if let (Some(aid), Some(full_text)) =
            (source["arxiv_id"].as_str(), source["content"].as_str())
        {
            if full_text.chars().count() > PAPER_FANIN_MAX_TEXT_CHARS {
                let meth = method_excerpt(full_text, 450);
                let exps = experiments_excerpt(full_text, 350);
                let lims = limitations_excerpt(full_text, 300);
                if !meth.is_empty() || !exps.is_empty() || !lims.is_empty() {
                    section_digests.insert(
                        aid.to_string(),
                        json!({"method": meth, "experiments": exps, "limitations": lims}),
                    );
                }
            }
        }
        prepared.extend(survey_working_set(&[source], &request.direction));
    }
    if prepared.len() != request.seed_arxiv_ids.len() {
        return Err("research_survey_missing_evidence".into());
    }
    let batch = survey::plan_batches(&prepared)
        .into_iter()
        .nth(usize::try_from(phase.ordinal() - 1).map_err(|_| "research_survey_invalid_job")?)
        .ok_or("research_survey_missing_evidence")?;
    let papers = batch["papers"]
        .as_array()
        .ok_or("research_survey_unverified_map")?;
    let paper_ids = papers
        .iter()
        .map(|paper| paper["arxiv_id"].as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or("research_survey_unverified_map")?;
    let batch_digests: serde_json::Map<String, Value> = paper_ids
        .iter()
        .filter_map(|id| {
            section_digests
                .get(id)
                .map(|digest| (id.clone(), digest.clone()))
        })
        .collect();
    let mut payload = json!({
        "direction":request.direction,"cards":batch["cards"],
        "instruction":"Return summary (<=1600 chars), support, counterevidence (each <=1600 chars), and one method_matrix row per paper. Use paper (exact arxiv_id without prefix), method, core_mechanism, assumptions, models_and_scales (exact backbone model names, release generation, parameter count), evaluation_tasks (exact benchmarks with years & baselines), budget (include units), limitation (specific failure regime). Use concise phrases in the requested language and null for unavailable details. Preserve competing solutions and negative results.",
        "lang":request.lang
    });
    if !batch_digests.is_empty() {
        payload["deep_section_excerpts"] = Value::Object(batch_digests);
    }
    Ok(SurveyInput {
        paper_ids,
        evidence_sha256: format!("{:x}", Sha256::digest(sorted_bytes(batch["cards"].clone()))),
        payload,
        reply: SurveyReply::Map {
            papers: papers.clone(),
        },
    })
}

fn prepare_synthesis(
    task: &str,
    run: &Value,
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
) -> Result<SurveyInput, String> {
    let input = map::synthesis_input(task, run).ok_or("research_survey_unverified_map")?;
    let summaries = vec![input["summary"].clone()];
    if survey::reduce_groups(&summaries)["needed"] != false {
        return Err("research_survey_reduce_required".into());
    }
    let matrix = input["matrix"]
        .as_array()
        .ok_or("research_survey_unverified_map")?
        .clone();
    let evidence_sha256 = format!("{:x}", Sha256::digest(sorted_bytes(input)));
    let payload = synthesis_payload(request, &summaries, &matrix);
    Ok(SurveyInput {
        paper_ids: request.seed_arxiv_ids.clone(),
        evidence_sha256,
        payload,
        reply: SurveyReply::Synthesis {
            summaries,
            matrix,
            evidence: None,
        },
    })
}

fn prepare_reduce(
    task: &str,
    run: &Value,
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
    phase: Phase,
    group: u64,
) -> Result<SurveyInput, String> {
    let summaries = map::reduction_summaries(task, run).ok_or("research_survey_unverified_map")?;
    if (summaries.len() as u64).checked_add(group) != Some(phase.ordinal()) {
        return Err("research_survey_invalid_job".into());
    }
    let index = usize::try_from(group - 1).map_err(|_| "research_survey_invalid_job")?;
    let group = survey::reduce_groups(&summaries)["groups"][index]
        .as_array()
        .ok_or("research_survey_reduce_not_needed")?
        .clone();
    let paper_ids = group
        .iter()
        .map(|summary| summary["paper_ids"].as_array())
        .collect::<Option<Vec<_>>>()
        .ok_or("research_survey_unverified_map")?
        .into_iter()
        .flatten()
        .map(|id| id.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or("research_survey_unverified_map")?;
    let evidence_sha256 = format!("{:x}", Sha256::digest(sorted_bytes(json!(summaries))));
    let payload = json!({
        "direction":request.direction,"lang":request.lang,"summaries":group,
        "instruction":"Combine this group into a JSON summary, support and counterevidence. Preserve competing findings and limitations from the input."
    });
    Ok(SurveyInput {
        paper_ids,
        evidence_sha256,
        payload,
        reply: SurveyReply::Reduce { group },
    })
}

fn prepare_multi_synthesis(
    task: &str,
    run: &Value,
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
    ordinal: u64,
) -> Result<SurveyInput, String> {
    let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let input =
        map::multi_synthesis_input(task, run, hash).ok_or("research_survey_unverified_map")?;
    if input.ordinal != ordinal
        || !survey::synthesis_fits(&input.summaries, input.reduced_from.as_deref())
    {
        return Err("research_survey_synthesis_input_not_ready".into());
    }
    Ok(SurveyInput {
        paper_ids: request.seed_arxiv_ids.clone(),
        evidence_sha256: input.evidence_digest(hash),
        payload: synthesis_payload(request, &input.summaries, &input.matrix),
        reply: SurveyReply::Synthesis {
            summaries: input.summaries,
            matrix: input.matrix,
            evidence: None,
        },
    })
}

fn synthesis_payload(
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
    summaries: &[Value],
    matrix: &[Value],
) -> Value {
    let assumption_landscape =
        tofu_paper::novelty_engine::extract_assumption_landscape(&[], matrix);
    json!({
        "direction":request.direction,"lang":request.lang,"summaries":summaries,"method_matrix":matrix,
        "assumption_landscape":assumption_landscape,
        "instruction":"Return survey_md in the requested language. Synthesize by mechanism. Explain which decision changes, who is affected and where comparable evidence conflicts. Cite paper IDs inline. Separate unmatched tasks, metrics and budgets. The peer table is added automatically. Return gap_map with clusters and open_gaps containing id, gap, why_open, failure_cause, consequence, scoped_claim, closest_work, counterevidence, falsifier, unknowns, kind_hint and evidence paper IDs. Ground gaps in the assumption landscape and rank by consequence and testability. Missing evidence alone cannot establish a gap."
    })
}

fn prepare_prompt(
    ctx: &ServeContext,
    run: &Value,
    request: &tofu_contracts::research_discovery_birth::BirthRequest,
    phase: Phase,
    identity: &Value,
    input: &mut SurveyInput,
    current_claim: impl Fn() -> Result<(), String>,
) -> Result<Value, String> {
    if let SurveyReply::Synthesis { evidence, .. } = &mut input.reply {
        if let Some((primary_cards, batch1_fallback)) =
            first_map_evidence(ctx, run, &request.direction, current_claim)?
        {
            for cards in std::iter::once(primary_cards).chain(batch1_fallback) {
                let mut payload = input.payload.clone();
                payload["evidence_cards"] = json!(cards.cards());
                payload["evidence_reference_instruction"] = json!("Each gap may include a textual gap field. To cite a provided evidence card, return a top-level evidence_refs array of objects with zero-based gap_index and its exact card_id. A reference identifies a source span. It does not certify support, contradiction, or novelty.");
                if let Ok(prompt) =
                    survey::request(identity, phase.name(), &payload, PAPER_SURVEY_CONTEXT_CHARS)
                {
                    *evidence = Some(cards);
                    return Ok(prompt);
                }
            }
        }
    }
    survey::request(
        identity,
        phase.name(),
        &input.payload,
        PAPER_SURVEY_CONTEXT_CHARS,
    )
    .map_err(|_| "research_survey_prompt_too_large".into())
}

fn first_map_evidence(
    ctx: &ServeContext,
    run: &Value,
    direction: &str,
    current_claim: impl Fn() -> Result<(), String>,
) -> Result<
    Option<(
        survey::VerifiedEvidenceCards,
        Option<survey::VerifiedEvidenceCards>,
    )>,
    String,
> {
    let first: State = serde_json::from_value(Phase::Map.retained(run).clone())
        .map_err(|_| "research_survey_unverified_map")?;
    let pins = run["checkpoint"][PLAN]["inputs"]
        .as_array()
        .ok_or("research_survey_unverified_harvest")?;
    // Aggregate evidence cards across ALL harvested pinned papers (not only Map batch 1),
    // while validating batch-1's hash integrity first and preserving verified batch-1 cards
    // as a fallback when the full-corpus card payload exceeds PAPER_SURVEY_CONTEXT_CHARS.
    let mut all_ids: Vec<String> = first.intent.paper_ids.clone();
    let mut seen: std::collections::HashSet<String> = all_ids.iter().cloned().collect();
    for pin in pins {
        if let Some(id) = pin["arxivId"].as_str().filter(|s| !s.is_empty()) {
            if seen.insert(id.to_string()) {
                all_ids.push(id.to_string());
            }
        }
    }
    let mut sources = serde_json::Map::new();
    let mut prepared = Vec::with_capacity(all_ids.len());
    let mut batch1_prepared = Vec::with_capacity(first.intent.paper_ids.len());
    let batch1_set: std::collections::HashSet<&str> =
        first.intent.paper_ids.iter().map(String::as_str).collect();
    for id in &all_ids {
        current_claim()?;
        let pin = pins
            .iter()
            .find(|pin| pin["arxivId"] == id.as_str())
            .ok_or("research_survey_unverified_harvest")?;
        let source = frozen_survey_source(ctx, pin)?;
        let working = survey_working_set(std::slice::from_ref(&source), direction);
        if batch1_set.contains(id.as_str()) {
            batch1_prepared.extend(working.clone());
        }
        prepared.extend(working);
        let mut snapshot = source;
        snapshot["content"] = json!(snapshot["content"]
            .as_str()
            .ok_or("research_survey_source_changed")?
            .chars()
            .take(PAPER_FANIN_MAX_TEXT_CHARS)
            .collect::<String>());
        sources.insert(id.clone(), snapshot);
    }
    let batch1_cards = survey::stamp_evidence_cards(&batch1_prepared);
    let digest = format!("{:x}", Sha256::digest(sorted_bytes(json!(batch1_cards))));
    if digest != first.intent.evidence_sha256 {
        return Ok(None);
    }
    let sources_value = Value::Object(sources);
    let verified_batch1 = survey::VerifiedEvidenceCards::verify(batch1_cards, &sources_value);
    if all_ids.len() == first.intent.paper_ids.len() {
        return Ok(verified_batch1.map(|cards| (cards, None)));
    }
    let verified_all = survey::VerifiedEvidenceCards::verify(
        survey::stamp_evidence_cards(&prepared),
        &sources_value,
    );
    Ok(match (verified_all, verified_batch1) {
        (Some(all), fallback) => Some((all, fallback)),
        (None, Some(batch1)) => Some((batch1, None)),
        (None, None) => None,
    })
}

fn frozen_survey_source(ctx: &ServeContext, pin: &Value) -> Result<Value, String> {
    let owner = ctx.owner_user_id;
    let lookup = json!({"user_id":owner,"id":pin["paperId"]});
    let row = ctx
        .client
        .query("paper.library.reader", lookup.as_object(), None, None)
        .map_err(|error| error.code)?;
    let text = row["parsedText"]
        .as_str()
        .ok_or("research_survey_source_changed")?;
    if row["id"] != pin["paperId"]
        || row["arxivId"] != pin["arxivId"]
        || row["paperHash"] != pin["paperHash"]
        || row["parserVersion"] != pin["parserVersion"]
        || row["updatedAt"] != pin["updatedAt"]
        || pin["parsedTextSha256"] != format!("{:x}", Sha256::digest(text.as_bytes()))
    {
        return Err("research_survey_source_changed".into());
    }
    Ok(
        json!({"arxiv_id":pin["arxivId"],"paper_hash":pin["paperHash"],
        "source_version":pin["arxivId"],"parser_version":pin["parserVersion"],
        "source_total_chars":pin["parsedTextLength"],"title":row["title"],
        "source":"parsed_text","content":text}),
    )
}
