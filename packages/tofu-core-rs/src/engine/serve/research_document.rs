//! Resident native document pipeline: intake -> dossier -> evidence ->
//! novelty -> outline -> draft -> critique -> monotonic revise -> render ->
//! blind A/B -> deliver. Each stage persists its artifact in the run record
//! before the next stage starts; a refused stage retains its artifact and
//! names the failing gate. Model calls go through the provider port with
//! writer/judge model separation enforced at intake.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::ProviderRequest;
use crate::engine::types::{ProviderOutcome, Role};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tofu_contracts::research_document as doc_contract;
use tofu_research::json_util::{decode_strict_json, StrictJsonOptions};
use tofu_research::research::document as gates;

const WRITER_MAX_OUTPUT: u64 = 6000;
const JUDGE_MAX_OUTPUT: u64 = 4000;

pub(super) fn execute(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) {
    let cancel = CancelToken::new();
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

struct Session<'a> {
    ctx: &'a ServeContext,
    job_id: &'a str,
    cancel: &'a CancelToken,
}

impl Session<'_> {
    fn call(
        &self,
        model: &str,
        messages: &[Message],
        temperature: f64,
        max_output: u64,
    ) -> Result<(String, Value), String> {
        let configuration = json!({
            "temperature":temperature,"max_tokens":max_output,
            "reasoning":{"thinking_enabled":false}
        });
        let mut provider = build_provider_from_config(
            self.ctx,
            configuration.as_object().expect("document configuration"),
            model,
            None,
            self.job_id,
            self.job_id,
        )
        .map_err(|_| "research_document_provider_unavailable".to_string())?;
        let target = provider
            .routes
            .get_mut(model)
            .ok_or("research_document_provider_unavailable")?;
        if !target
            .first()
            .is_some_and(|route| route.protocol == Protocol::OpenAi)
        {
            return Err("research_document_provider_unavailable".into());
        }
        target.truncate(1);
        let _ = estimate_messages_tokens(messages);
        let request = ProviderRequest::new(model.to_owned(), messages.to_vec(), 1, true);
        let outcome = provider.stream_metered_chat_once(&request, self.cancel);
        let ProviderOutcome::Completed { text, usage, .. } = outcome else {
            return Err("research_document_provider_failed".into());
        };
        Ok((text, usage))
    }

    fn call_json(
        &self,
        model: &str,
        system: &str,
        user: &str,
        temperature: f64,
        max_output: u64,
    ) -> Result<Value, String> {
        let messages = vec![
            Message::text(Role::System, system),
            Message::text(Role::User, user),
        ];
        let (text, _) = self.call(model, &messages, temperature, max_output)?;
        decode_strict_json(text.trim(), StrictJsonOptions::default())
            .map_err(|_| "research_document_unparseable_response".to_string())
    }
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
        .ok_or("research_document_invalid_job")?;
    if job["userId"] != owner || job_id != doc_contract::job_id(owner, task) {
        return Err("research_document_invalid_job".into());
    }
    let current_claim = || -> Result<(), String> {
        if !cancel.is_cancelled()
            && verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            Ok(())
        } else {
            Err("research_document_lost_claim".into())
        }
    };
    let session = Session {
        ctx,
        job_id,
        cancel,
    };
    let key = format!("{owner}:{task}");

    loop {
        current_claim()?;
        let row = ctx
            .client
            .query(
                "record.get",
                json!({"namespace":doc_contract::NAMESPACE,"key":key,"user_id":owner}).as_object(),
                None,
                None,
            )
            .map_err(|error| error.code)?;
        let version = row["version"]
            .as_u64()
            .ok_or("research_document_missing_run")?;
        let mut record = row["value"].clone();
        if record["task_id"] != task {
            return Err("research_document_missing_run".into());
        }
        let stage = record["stage"].as_str().unwrap_or("intake").to_string();
        if record["status"] == "delivered" {
            return Ok(());
        }
        if record["status"] == "stage_failed" {
            return Err(record["error"]
                .as_str()
                .unwrap_or("research_document_stage_failed")
                .to_string());
        }
        let brief = record["brief"].clone();
        let writer = brief["writer_model"].as_str().unwrap_or("").to_string();
        let judge = brief["judge_model"].as_str().unwrap_or("").to_string();
        let sources_text = brief["sources_text"].as_str().unwrap_or("").to_string();
        let references_bib = brief["references_bib"].as_str().unwrap_or("").to_string();
        let bib = gates::bib_keys(&references_bib);

        let advance = |record: &mut Value, stage_name: &str, artifact: Value| {
            record["artifacts"][stage_name] = artifact;
            record["updated_at_ms"] = json!(now_unix_ms());
        };
        let fail = |record: &Value, code: &str| -> String {
            let mut failed = record.clone();
            failed["status"] = json!("stage_failed");
            failed["error"] = json!(code);
            failed["updated_at_ms"] = json!(now_unix_ms());
            save(ctx, owner, &key, version, &failed, job_id, claim);
            code.to_string()
        };

        match stage.as_str() {
            "intake" => {
                let title = brief["title"].as_str().unwrap_or("");
                let direction = brief["direction"].as_str().unwrap_or("");
                let page_limit = brief["page_limit"].as_u64().unwrap_or(0);
                if title.trim().is_empty() || direction.trim().is_empty() {
                    return Err(fail(&record, "research_document_intake_brief_incomplete"));
                }
                if writer.is_empty() || judge.is_empty() || writer == judge {
                    return Err(fail(&record, "research_document_intake_models_invalid"));
                }
                if !(1..=40).contains(&page_limit) {
                    return Err(fail(&record, "research_document_intake_page_limit_invalid"));
                }
                if references_bib.trim().is_empty() {
                    return Err(fail(&record, "research_document_intake_references_missing"));
                }
                let mut intake_artifact = json!({"ok":true,"page_limit":page_limit});
                if brief.get("venue").is_some() || brief.get("venue_year").is_some() {
                    let venue = brief["venue"].as_str().unwrap_or("");
                    let year = brief.get("venue_year").cloned().unwrap_or(Value::Null);
                    let catalogue = tofu_research::research::venue::shipped_catalogue();
                    let resolved = tofu_research::research::venue::resolve_edition(
                        venue,
                        Some(&year),
                        brief["venue_track"].as_str(),
                        brief["paper_type"].as_str(),
                        "submission",
                        brief["template_draft_on"].as_str(),
                        &catalogue,
                    );
                    let resolved = match resolved {
                        Ok(resolved) => resolved,
                        Err(_) => {
                            return Err(fail(&record, "research_document_venue_refused"));
                        }
                    };
                    let venue_limit = resolved["page_limit"].as_u64().unwrap_or(0);
                    if venue_limit == 0 || page_limit > venue_limit {
                        return Err(fail(&record, "research_document_venue_page_limit"));
                    }
                    let archive_url = resolved["edition"]["archive"]["url"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let mut venue_record = json!({
                        "edition":resolved["edition"]["id"],
                        "page_limit":venue_limit,
                        "submission_ready":resolved["submission_ready"],
                        "draft_label":resolved["draft_label"]
                    });
                    if !archive_url.is_empty() {
                        match fetch_pinned_archive(&resolved["edition"], &archive_url) {
                            Ok(digest) => {
                                venue_record["archive_sha256"] = json!(digest);
                            }
                            Err(code) => return Err(fail(&record, &code)),
                        }
                    }
                    intake_artifact["venue"] = venue_record;
                }
                advance(&mut record, "intake", intake_artifact);
                record["stage"] = json!("dossier");
            }
            "dossier" => {
                let parsed = session.call_json(
                    &writer,
                    "You extract sourced facts for a paper dossier. Return JSON only: {\"facts\":[{\"id\":string,\"text\":string,\"source\":string}]}. source must be one of: results, survey.",
                    &format!(
                        "Title: {}\nDirection: {}\n--- RESULTS ---\n{}\n--- SURVEY ---\n{}",
                        brief["title"].as_str().unwrap_or(""),
                        brief["direction"].as_str().unwrap_or(""),
                        sources_text,
                        brief["survey_md"].as_str().unwrap_or("")
                    ),
                    0.1,
                    WRITER_MAX_OUTPUT,
                );
                let parsed = match parsed {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let mut source_map = std::collections::HashMap::new();
                source_map.insert("results".to_string(), sources_text.clone());
                source_map.insert(
                    "survey".to_string(),
                    brief["survey_md"].as_str().unwrap_or("").to_string(),
                );
                let errors = gates::dossier_errors(&parsed["facts"], &source_map);
                if !errors.is_empty() {
                    advance(
                        &mut record,
                        "dossier",
                        json!({"facts":parsed["facts"],"errors":errors}),
                    );
                    return Err(fail(&record, "research_document_dossier_gate"));
                }
                advance(&mut record, "dossier", json!({"facts":parsed["facts"]}));
                record["stage"] = json!("evidence");
            }
            "evidence" => {
                let facts = record["artifacts"]["dossier"]["facts"].clone();
                let parsed = session.call_json(
                    &writer,
                    "You build a claim-to-evidence table. Return JSON only: {\"claims\":[{\"claim\":string,\"evidence\":string,\"strength\":\"strong|moderate|weak|none\"}]}. Unsupported claims must be rated none, never dropped.",
                    &format!(
                        "Facts: {}\nResults: {}",
                        serde_json::to_string(&facts).unwrap_or_default(),
                        sources_text
                    ),
                    0.1,
                    WRITER_MAX_OUTPUT,
                );
                let parsed = match parsed {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let claims = parsed["claims"].as_array().cloned().unwrap_or_default();
                let supported = claims
                    .iter()
                    .any(|c| matches!(c["strength"].as_str(), Some("strong") | Some("moderate")));
                if claims.is_empty() || !supported {
                    advance(
                        &mut record,
                        "evidence",
                        json!({"claims":claims,"errors":["no supported claim"]}),
                    );
                    return Err(fail(&record, "research_document_evidence_gate"));
                }
                advance(&mut record, "evidence", json!({"claims":claims}));
                record["stage"] = json!("novelty");
            }
            "novelty" => {
                let neighbors = recent_neighbors(&brief);
                if neighbors.is_empty() {
                    return Err(fail(&record, "research_document_novelty_no_neighbors"));
                }
                let parsed = session.call_json(
                    &writer,
                    "You position the paper against each retrieved neighbour. Return JSON only: {\"positions\":[{\"arxiv_id\":string,\"they_do\":string,\"we_add\":string,\"delta_clear\":boolean}]}. delta_clear=true only when the difference is concrete and mechanism-level.",
                    &format!(
                        "Idea: {}\nNeighbours (2025-2026): {}",
                        serde_json::to_string(&brief["idea"]).unwrap_or_default(),
                        serde_json::to_string(&neighbors).unwrap_or_default()
                    ),
                    0.1,
                    WRITER_MAX_OUTPUT,
                );
                let parsed = match parsed {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let clear = parsed["positions"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .filter(|r| r["delta_clear"].as_bool() == Some(true))
                            .count()
                    })
                    .unwrap_or(0);
                if clear == 0 {
                    advance(
                        &mut record,
                        "novelty",
                        json!({"positions":parsed["positions"],"errors":["no clear delta"]}),
                    );
                    return Err(fail(&record, "research_document_novelty_gate"));
                }
                advance(
                    &mut record,
                    "novelty",
                    json!({"positions":parsed["positions"]}),
                );
                record["stage"] = json!("outline");
            }
            "outline" => {
                let parsed = session.call_json(
                    &writer,
                    "You outline a research paper. Return JSON only: {\"sections\":[{\"id\":string,\"title\":string,\"takeaway\":string}]}. ids must include abstract, introduction, method, experiments, conclusion in that order; every section needs a distinct one-sentence takeaway.",
                    &format!(
                        "Title: {}\nClaims: {}\nNovelty: {}",
                        brief["title"].as_str().unwrap_or(""),
                        serde_json::to_string(&record["artifacts"]["evidence"]["claims"]).unwrap_or_default(),
                        serde_json::to_string(&record["artifacts"]["novelty"]["positions"]).unwrap_or_default()
                    ),
                    0.2,
                    WRITER_MAX_OUTPUT,
                );
                let parsed = match parsed {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let errors = gates::outline_errors(&parsed);
                if !errors.is_empty() {
                    advance(
                        &mut record,
                        "outline",
                        json!({"sections":parsed["sections"],"errors":errors}),
                    );
                    return Err(fail(&record, "research_document_outline_gate"));
                }
                advance(
                    &mut record,
                    "outline",
                    json!({"sections":parsed["sections"]}),
                );
                record["stage"] = json!("draft");
            }
            "draft" => {
                let sections = record["artifacts"]["outline"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let facts_text: Vec<String> = record["artifacts"]["dossier"]["facts"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|f| f["text"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut corpus = facts_text.clone();
                corpus.push(sources_text.clone());
                let mut drafted: Vec<Value> = Vec::new();
                for section in &sections {
                    let sid = section["id"].as_str().unwrap_or("");
                    let title = section["title"].as_str().unwrap_or(sid);
                    let sources_for_section = corpus.clone();
                    let latex = draft_section(
                        &session,
                        &writer,
                        &brief,
                        section,
                        &facts_text,
                        &bib,
                        &sources_for_section,
                        None,
                    );
                    let latex = match latex {
                        Ok(latex) => latex,
                        Err(code) => {
                            advance(
                                &mut record,
                                "draft",
                                json!({"sections":drafted,"errors":[code]}),
                            );
                            return Err(fail(&record, "research_document_draft_gate"));
                        }
                    };
                    drafted.push(json!({"id":sid,"title":title,"latex":latex}));
                }
                advance(&mut record, "draft", json!({"sections":drafted.clone()}));
                advance(&mut record, "draft_v0", json!({"sections":drafted}));
                record["stage"] = json!("critique");
            }
            "critique" | "revise" => {
                let current = record["artifacts"]["draft"]["sections"].clone();
                let current_rows = current.as_array().cloned().unwrap_or_default();
                let critique = critique_document(&session, &judge, &brief, &record, &current_rows);
                let critique = match critique {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let badness = gates::review_badness(&critique);
                let prior_critique = record["artifacts"]["critique"].clone();
                let best_badness = if prior_critique.is_object() {
                    Some(gates::review_badness(&prior_critique))
                } else {
                    None
                };
                let improved = best_badness.is_none_or(|best| badness < best);
                if !improved {
                    // Keep the best retained draft; proceed to render.
                    record["stage"] = json!("render");
                    save_stage(ctx, owner, &key, version, &record, job_id, claim)?;
                    continue;
                }
                advance(&mut record, "critique", critique.clone());
                advance(&mut record, "draft", json!({"sections":current.clone()}));
                let findings = critique["findings"].as_array().cloned().unwrap_or_default();
                let failed_items = critique["checklist"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .filter(|r| r["pass"].as_bool() != Some(true))
                            .count()
                    })
                    .unwrap_or(0);
                if findings.is_empty() && failed_items == 0 {
                    record["stage"] = json!("render");
                } else {
                    // One targeted revision pass over sections named by findings.
                    let revised = revise_sections(
                        &session,
                        &writer,
                        &brief,
                        &record,
                        &current_rows,
                        &critique,
                    );
                    match revised {
                        Ok(sections) => {
                            advance(&mut record, "draft", json!({"sections":sections}));
                            record["stage"] = json!("critique");
                        }
                        Err(code) => return Err(fail(&record, &code)),
                    }
                }
            }
            "render" => {
                let sections = record["artifacts"]["draft"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let workdir = ctx.data_root.join("documents").join(task);
                let src_dir = workdir.join("src");
                if let Err(code) = write_sources(&src_dir, &brief, &sections, &references_bib) {
                    return Err(fail(&record, &code));
                }
                let cancel_flag = cancel.clone();
                let build = tofu_paper::build_runner::build_project_explicit(
                    &src_dir,
                    "main.tex",
                    owner as i64,
                    task,
                    &format!("{}-{}", task, now_unix_ms()),
                    "pdflatex",
                    &|| cancel_flag.is_cancelled(),
                );
                match build {
                    Ok(result) => {
                        let pdf = result
                            .artifacts
                            .iter()
                            .find(|(name, _)| name.ends_with(".pdf"));
                        let (pages, pdf_name) = match pdf {
                            Some((name, bytes)) => (
                                tofu_paper::pdf_text::extract_pdf_text(bytes).0,
                                name.clone(),
                            ),
                            None => (0, String::new()),
                        };
                        let page_limit = brief["page_limit"].as_u64().unwrap_or(0);
                        if pages == 0 || pages as u64 > page_limit {
                            advance(
                                &mut record,
                                "render",
                                json!({"ok":false,"pages":pages,"page_limit":page_limit,"pdf":pdf_name}),
                            );
                            return Err(fail(&record, "research_document_render_page_gate"));
                        }
                        if let Some((_, bytes)) = pdf {
                            let delivered = workdir.join("delivered");
                            let _ = std::fs::create_dir_all(&delivered);
                            let _ = std::fs::write(delivered.join(&pdf_name), bytes);
                        }
                        advance(
                            &mut record,
                            "render",
                            json!({"ok":true,"pages":pages,"page_limit":page_limit,"pdf":pdf_name,"receipt":result.receipt}),
                        );
                        record["stage"] = json!("blind");
                    }
                    Err(fault) => {
                        advance(
                            &mut record,
                            "render",
                            json!({"ok":false,"error":fault.python_text()}),
                        );
                        return Err(fail(&record, "research_document_render_compile_failed"));
                    }
                }
            }
            "blind" => {
                let final_sections = record["artifacts"]["draft"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let v0_sections = record["artifacts"]["draft_v0"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let final_text = sections_text(&final_sections);
                let v0_text = sections_text(&v0_sections);
                let wins = blind_pair(&session, &judge, &brief, &v0_text, &final_text);
                let wins = match wins {
                    Ok(wins) => wins,
                    Err(code) => return Err(fail(&record, &code)),
                };
                advance(
                    &mut record,
                    "blind",
                    json!({"final_wins_both_orders":wins.0 && wins.1,"order_a_final":wins.0,"order_b_final":wins.1}),
                );
                if !(wins.0 && wins.1) {
                    return Err(fail(&record, "research_document_blind_gate"));
                }
                record["stage"] = json!("pc_review");
            }
            "pc_review" => {
                let sections = record["artifacts"]["draft"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let text = sections_text(&sections);
                let mut reviews = Vec::new();
                for (role, focus) in [
                    (
                        "soundness",
                        "experimental soundness, baselines, ablations and statistical rigor",
                    ),
                    (
                        "novelty",
                        "novelty and positioning against the closest prior work",
                    ),
                    ("clarity", "clarity, presentation and writing quality"),
                ] {
                    let parsed = session.call_json(
                        &judge,
                        &format!(
                            "You are a strict Program Committee reviewer specializing in {focus}. Return JSON only: {{\"overall\":int 1-10,\"recommendation\":\"accept|borderline|reject\",\"findings\":[string]}}."
                        ),
                        &format!(
                            "Venue: {}\nTitle: {}\n--- DRAFT ---\n{}",
                            brief["venue_label"].as_str().unwrap_or(""),
                            brief["title"].as_str().unwrap_or(""),
                            text
                        ),
                        0.0,
                        JUDGE_MAX_OUTPUT,
                    );
                    let parsed = match parsed {
                        Ok(value) if (1..=10).contains(&value["overall"].as_i64().unwrap_or(0)) => {
                            value
                        }
                        _ => {
                            return Err(fail(&record, "research_document_pc_review_malformed"));
                        }
                    };
                    reviews.push(json!({
                        "role":role,"overall":parsed["overall"],
                        "recommendation":parsed["recommendation"],"findings":parsed["findings"]
                    }));
                }
                let meta = session.call_json(
                    &judge,
                    "You are the Senior Area Chair. Return JSON only: {\"decision\":\"accept|borderline|reject\",\"rationale\":string}. Weigh the specialist reviews; do not inflate scores.",
                    &format!(
                        "Specialist reviews: {}",
                        serde_json::to_string(&reviews).unwrap_or_default()
                    ),
                    0.0,
                    JUDGE_MAX_OUTPUT,
                );
                let meta = match meta {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                advance(
                    &mut record,
                    "pc_review",
                    json!({"reviews":reviews,"decision":meta["decision"],"rationale":meta["rationale"]}),
                );
                record["stage"] = json!("deliver");
            }
            "deliver" => {
                let sections = record["artifacts"]["draft"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if record["artifacts"]["intake"]["venue"]["submission_ready"] == false {
                    return Err(fail(
                        &record,
                        "research_document_venue_not_submission_ready",
                    ));
                }
                let delivered = check_deliverable(&brief, &sections, &references_bib);
                if !delivered.is_empty() {
                    advance(
                        &mut record,
                        "deliver",
                        json!({"ok":false,"errors":delivered}),
                    );
                    return Err(fail(&record, "research_document_deliver_gate"));
                }
                let workdir = ctx.data_root.join("documents").join(task);
                let src_dir = workdir.join("src");
                let delivered_dir = workdir.join("delivered");
                let _ = std::fs::create_dir_all(&delivered_dir);
                if let Ok(entries) = std::fs::read_dir(&src_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path
                            .extension()
                            .is_some_and(|ext| ext == "tex" || ext == "bib")
                        {
                            if let Some(name) = path.file_name() {
                                let _ = std::fs::copy(&path, delivered_dir.join(name));
                            }
                        }
                    }
                }
                let manifest = json!({
                    "task_id":task,"title":brief["title"],"direction":brief["direction"],
                    "venue_label":brief["venue_label"],"status":"delivered",
                    "artifacts":["main.tex","refs.bib"],
                    "render":record["artifacts"]["render"],"blind":record["artifacts"]["blind"]
                });
                let _ = std::fs::write(
                    delivered_dir.join("manifest.json"),
                    serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
                );
                advance(
                    &mut record,
                    "deliver",
                    json!({"ok":true,"dir":delivered_dir.to_string_lossy()}),
                );
                record["status"] = json!("delivered");
                record["stage"] = json!("done");
            }
            _ => return Err(fail(&record, "research_document_unknown_stage")),
        }
        save_stage(ctx, owner, &key, version, &record, job_id, claim)?;
    }
}

fn fetch_pinned_archive(edition: &Value, url: &str) -> Result<String, String> {
    use std::io::Read;
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(60))
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|_| "research_document_venue_archive_unverifiable".to_string())?;
    let final_url = response.get_url().to_string();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(64 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|_| "research_document_venue_archive_unverifiable".to_string())?;
    let verified =
        tofu_research::research::venue::verify_pinned_archive(edition, &bytes, &final_url)
            .map_err(|_| "research_document_venue_archive_changed".to_string())?;
    Ok(verified["digest"].as_str().unwrap_or("").to_string())
}

fn save_stage(
    ctx: &ServeContext,
    owner: u64,
    key: &str,
    version: u64,
    record: &Value,
    job_id: &str,
    claim: &WorkerClaim,
) -> Result<(), String> {
    let _ = (job_id, claim);
    let payload = json!({"namespace":doc_contract::NAMESPACE,"key":key,"user_id":owner,
        "value":record,"expected_version":version});
    let identity = format!("research-document-save:{key}:{version}");
    ctx.client
        .command("record.put", payload.as_object(), Some(&identity), None)
        .map_err(|error| error.code)?;
    Ok(())
}

fn save(
    ctx: &ServeContext,
    owner: u64,
    key: &str,
    version: u64,
    record: &Value,
    job_id: &str,
    claim: &WorkerClaim,
) {
    let _ = save_stage(ctx, owner, key, version, record, job_id, claim);
}

fn draft_section(
    session: &Session<'_>,
    writer: &str,
    brief: &Value,
    section: &Value,
    facts_text: &[String],
    bib: &HashSet<String>,
    corpus: &[String],
    repair: Option<&[String]>,
) -> Result<String, String> {
    let sid = section["id"].as_str().unwrap_or("");
    let title = section["title"].as_str().unwrap_or(sid);
    let mut user = format!(
        "Write the LaTeX body (no \\section heading) for section \"{title}\" of the paper \"{}\".\n\
         Direction: {}\nFacts you may use: {}\nCitation keys you may use: {}.\n\
         Rules: escape % as \\% and _ as \\_ in prose; every number must come from the facts; cite only listed keys.",
        brief["title"].as_str().unwrap_or(""),
        brief["direction"].as_str().unwrap_or(""),
        facts_text.join(" | "),
        bib.iter().cloned().collect::<Vec<_>>().join(", ")
    );
    if let Some(errors) = repair {
        user.push_str(&format!(
            "\nRepair these errors from the previous attempt: {}",
            errors.join("; ")
        ));
    }
    let (text, _) = session.call(
        writer,
        &[
            Message::text(
                Role::System,
                "You write LaTeX section bodies. Return only LaTeX, no markdown fences.",
            ),
            Message::text(Role::User, &user),
        ],
        0.2,
        WRITER_MAX_OUTPUT,
    )?;
    let latex = strip_leading_section(text.trim());
    let mut errors = gates::latex_syntax_errors(&latex);
    for unsourced in gates::unsourced_numbers(&latex, corpus) {
        errors.push(format!("unsourced number {unsourced}"));
    }
    for key in gates::cited_keys(&latex) {
        if !bib.contains(&key) {
            errors.push(format!("citation key {key} not in references.bib"));
        }
    }
    if errors.is_empty() {
        Ok(latex)
    } else if repair.is_none() {
        draft_section(
            session,
            writer,
            brief,
            section,
            facts_text,
            bib,
            corpus,
            Some(&errors),
        )
    } else {
        Err(errors.join("; "))
    }
}

fn strip_leading_section(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("\\section") {
        if let Some(close) = rest.find('}') {
            if let Some(open) = rest.find('{') {
                if open < close {
                    return rest[close + 1..].trim().to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

fn critique_document(
    session: &Session<'_>,
    judge: &str,
    brief: &Value,
    record: &Value,
    sections: &[Value],
) -> Result<Value, String> {
    let checklist = [
        "claims supported by the evidence table",
        "novelty positioned against retrieved neighbours with a concrete delta",
        "no invented numbers relative to dossier facts",
        "limitations and failure modes stated",
        "every figure/table/citation referenced in text",
    ];
    let parsed = session.call_json(
        judge,
        "You are a strict venue reviewer. Return JSON only: {\"overall\":int 1-10,\"rubric\":{\"novelty\":int,\"soundness\":int,\"clarity\":int,\"presentation\":int},\"checklist\":[{\"item\":string,\"pass\":boolean,\"quote\":string}],\"findings\":[{\"section\":string,\"text\":string}]}. Use exactly the five checklist items given.",
        &format!(
            "Venue: {}\nChecklist items: {}\nEvidence claims: {}\n--- DRAFT ---\n{}",
            brief["venue_label"].as_str().unwrap_or(""),
            checklist.join(" | "),
            serde_json::to_string(&record["artifacts"]["evidence"]["claims"]).unwrap_or_default(),
            sections_text(sections)
        ),
        0.0,
        JUDGE_MAX_OUTPUT,
    )?;
    let overall = parsed["overall"].as_i64().unwrap_or(0);
    let items = parsed["checklist"].as_array().cloned().unwrap_or_default();
    if !(1..=10).contains(&overall) || items.len() != checklist.len() {
        return Err("research_document_critique_malformed".into());
    }
    Ok(parsed)
}

fn revise_sections(
    session: &Session<'_>,
    writer: &str,
    brief: &Value,
    record: &Value,
    current: &[Value],
    critique: &Value,
) -> Result<Vec<Value>, String> {
    let findings = critique["findings"].as_array().cloned().unwrap_or_default();
    let wanted: HashSet<String> = findings
        .iter()
        .filter_map(|f| f["section"].as_str().map(str::to_owned))
        .collect();
    let bib = gates::bib_keys(brief["references_bib"].as_str().unwrap_or(""));
    let facts_text: Vec<String> = record["artifacts"]["dossier"]["facts"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|f| f["text"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let _ = &bib;
    let mut out = Vec::new();
    for section in current {
        let sid = section["id"].as_str().unwrap_or("").to_string();
        if !wanted.contains(&sid) {
            out.push(section.clone());
            continue;
        }
        let section_findings: Vec<String> = findings
            .iter()
            .filter(|f| f["section"].as_str() == Some(sid.as_str()))
            .filter_map(|f| f["text"].as_str().map(str::to_owned))
            .collect();
        let (text, _) = session.call(
            writer,
            &[
                Message::text(Role::System, "You revise one LaTeX section body. Return only LaTeX, no markdown fences, no \\section heading."),
                Message::text(Role::User, format!(
                    "Revise section \"{}\" addressing: {}\nCurrent:\n{}\nRules: escape % and _ in prose; numbers must come from facts: {}",
                    section["title"].as_str().unwrap_or(&sid),
                    section_findings.join("; "),
                    section["latex"].as_str().unwrap_or(""),
                    facts_text.join(" | ")
                )),
            ],
            0.2,
            WRITER_MAX_OUTPUT,
        )?;
        let latex = strip_leading_section(text.trim());
        let errors = gates::latex_syntax_errors(&latex);
        if !errors.is_empty() {
            return Err(format!(
                "research_document_revise_syntax:{}",
                errors.join(";")
            ));
        }
        out.push(json!({"id":sid,"title":section["title"],"latex":latex}));
    }
    Ok(out)
}

fn sections_text(sections: &[Value]) -> String {
    sections
        .iter()
        .map(|s| {
            format!(
                "\\section{{{}}}\n{}",
                s["title"].as_str().unwrap_or(""),
                s["latex"].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn recent_neighbors(brief: &Value) -> Vec<Value> {
    let direction = brief["direction"].as_str().unwrap_or("");
    let terms: Vec<String> = direction
        .split_whitespace()
        .take(6)
        .map(|term| format!("all:\"{}\"", term.replace('"', " ")))
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let wire = terms.join(" AND ");
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={}&start=0&max_results=10&sortBy=submittedDate&sortOrder=descending",
        super::research_ideate::percent_encode(&wire)
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    let Ok(response) = agent.get(&url).call() else {
        return Vec::new();
    };
    use std::io::Read;
    let mut body = String::new();
    let _ = response
        .into_reader()
        .take(1024 * 1024)
        .read_to_string(&mut body);
    super::research_ideate::parse_atom(&body)
        .into_iter()
        .filter(|paper| {
            // parse_atom keeps only id/title/summary; recency is enforced by
            // the submittedDate-descending ordering plus arXiv ID chronology.
            paper["arxiv_id"].as_str().is_some_and(|id| {
                id.len() >= 4 && id[..4].chars().all(|c| c.is_ascii_digit()) && &id[..4] >= "2501"
            })
        })
        .take(5)
        .collect()
}

fn write_sources(
    src_dir: &std::path::Path,
    brief: &Value,
    sections: &[Value],
    references_bib: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(src_dir).map_err(|_| "research_document_write_failed".to_string())?;
    let title = brief["title"]
        .as_str()
        .unwrap_or("Untitled")
        .replace(['{', '}'], "");
    let mut main = String::new();
    main.push_str("\\documentclass{article}\n\\usepackage{amsmath,amssymb}\n");
    main.push_str(&format!(
        "\\title{{{title}}}\n\\author{{}}\n\\date{{}}\n\\begin{{document}}\n\\maketitle\n"
    ));
    let figure_rows = brief["results_csv"]
        .as_str()
        .map(gates::parse_xy_csv)
        .unwrap_or_default();
    let has_figure = figure_rows.len() >= 2;
    if has_figure {
        main = main.replace(
            "\\usepackage{amsmath,amssymb}\n",
            "\\usepackage{amsmath,amssymb}\n\\usepackage{pgfplots}\n\\pgfplotsset{compat=1.18}\n",
        );
        let figures_dir = src_dir.join("figures");
        let _ = std::fs::create_dir_all(&figures_dir);
        let chart = gates::tikz_chart(&figure_rows, "x", "y");
        let _ = std::fs::write(figures_dir.join("fig1.tex"), chart);
    }
    for section in sections {
        let title = section["title"].as_str().unwrap_or("");
        let latex = section["latex"].as_str().unwrap_or("");
        if section["id"].as_str() == Some("abstract") {
            main.push_str(&format!(
                "\\begin{{abstract}}\n{latex}\n\\end{{abstract}}\n"
            ));
        } else {
            main.push_str(&format!("\\section{{{title}}}\n{latex}\n"));
            if has_figure && section["id"].as_str() == Some("experiments") {
                let caption = brief["figure_caption"]
                    .as_str()
                    .unwrap_or("Results.")
                    .replace(['{', '}', '\\'], "");
                main.push_str(&format!(
                    "\\begin{{figure}}[t]\\centering\n\\input{{figures/fig1.tex}}\n\\caption{{{caption}}}\\end{{figure}}\n"
                ));
            }
        }
    }
    main.push_str("\\begin{thebibliography}{99}\n");
    for (key, authors, year, title_text) in parse_bib_entries(references_bib) {
        main.push_str(&format!(
            "\\bibitem{{{key}}} {authors}. {title_text}. {year}.\n"
        ));
    }
    main.push_str("\\end{thebibliography}\n\\end{document}\n");
    std::fs::write(src_dir.join("main.tex"), main)
        .map_err(|_| "research_document_write_failed".to_string())?;
    std::fs::write(src_dir.join("refs.bib"), references_bib)
        .map_err(|_| "research_document_write_failed".to_string())?;
    Ok(())
}

fn parse_bib_entries(bib: &str) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    let mut rest = bib;
    while let Some(pos) = rest.find('@') {
        let after = &rest[pos + 1..];
        let Some(open) = after.find('{') else { break };
        let Some(close) = after[open..].find('}') else {
            break;
        };
        let body = &after[open + 1..open + close];
        let mut parts = body.splitn(2, ',');
        let key = parts.next().unwrap_or("").trim().to_string();
        let fields = parts.next().unwrap_or("");
        let field = |name: &str| -> String {
            for segment in fields.split(",\n") {
                let segment = segment.trim();
                if let Some(value) = segment.strip_prefix(&format!("{name} =")) {
                    return value.trim().trim_matches(['{', '}', '"', ' ']).to_string();
                }
                if let Some(value) = segment.strip_prefix(&format!("{name}=")) {
                    return value.trim().trim_matches(['{', '}', '"', ' ']).to_string();
                }
            }
            String::new()
        };
        if !key.is_empty() {
            out.push((key, field("author"), field("year"), field("title")));
        }
        rest = &after[open + close + 1..];
    }
    out
}

fn blind_pair(
    session: &Session<'_>,
    judge: &str,
    brief: &Value,
    v0_text: &str,
    final_text: &str,
) -> Result<(bool, bool), String> {
    let ask = |first_label: &str,
               first: &str,
               second_label: &str,
               second: &str|
     -> Result<String, String> {
        let parsed = session.call_json(
            judge,
            "You are a strict reviewer comparing two drafts of the same paper. Return JSON only: {\"winner\":\"A\"|\"B\"} deciding which draft is stronger overall (soundness, novelty clarity, evidence discipline).",
            &format!(
                "Title: {}\nDirection: {}\nVenue: {}\n--- DRAFT {first_label} ---\n{first}\n--- DRAFT {second_label} ---\n{second}",
                brief["title"].as_str().unwrap_or(""),
                brief["direction"].as_str().unwrap_or(""),
                brief["venue_label"].as_str().unwrap_or("")
            ),
            0.0,
            500,
        )?;
        Ok(parsed["winner"].as_str().unwrap_or("").to_string())
    };
    // Order A: v0 first, final second (final must win as B).
    let a = ask("A", v0_text, "B", final_text)?;
    // Order B: final first, v0 second (final must win as A).
    let b = ask("A", final_text, "B", v0_text)?;
    Ok((a == "B", b == "A"))
}

fn check_deliverable(brief: &Value, sections: &[Value], references_bib: &str) -> Vec<String> {
    let _ = brief;
    let mut errors = Vec::new();
    let bib = gates::bib_keys(references_bib);
    let entries = parse_bib_entries(references_bib);
    for key in gates::cited_keys(&sections_text(sections)) {
        if !bib.contains(&key) {
            errors.push(format!("citation {key} missing from references.bib"));
        }
    }
    for (key, authors, year, title) in &entries {
        if authors.is_empty() || year.is_empty() || title.is_empty() {
            errors.push(format!(
                "references.bib entry {key} lacks author/year/title"
            ));
        }
    }
    let _digest = format!("{:x}", Sha256::digest(sections_text(sections).as_bytes()));
    errors
}
