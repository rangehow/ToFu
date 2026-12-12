//! Resident native CCF-A document pipeline:
//! intake -> dossier -> evidence -> novelty -> outline -> draft ->
//! critique <-> monotonic revise -> render (official kit, pure-vector figures,
//! log/font/PNG QA) -> strictly style-blind A/B -> 3-specialist CCF-A PC
//! review and Area Chair closed-loop convergence -> deliver (provenance,
//! ablation completeness, and public OpenAlex/Crossref/arXiv citation audit).
//!
//! Each stage persists its artifact in the run record before the next stage
//! starts; a refused stage retains its artifact and names the failing gate.
//! Writer/judge model separation is enforced at intake; blind A/B remains
//! strictly style-blind (no lint/checklist leakage); revision & PC loops
//! terminate strictly on lexicographic monotonic descent (no magic round caps).

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::ProviderRequest;
use crate::engine::types::{ProviderOutcome, Role};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tofu_contracts::research_document as doc_contract;
use tofu_paper::bib_citations;
use tofu_paper::document_engine;
use tofu_research::json_util::{decode_strict_json, StrictJsonOptions};
use tofu_research::research::document as gates;
use tofu_research::research::figures::{self, PalettePreset};
use tofu_research::research::venue;
use tofu_research::research::writing_craft;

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
            "temperature": temperature, "max_tokens": max_output,
            "reasoning": {"thinking_enabled": false}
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
                json!({"namespace": doc_contract::NAMESPACE, "key": key, "user_id": owner})
                    .as_object(),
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
        let workdir = ctx.data_root.join("documents").join(task);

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
                let mut intake_artifact = json!({"ok": true, "page_limit": page_limit});
                if brief.get("venue").is_some_and(|v| !v.is_null())
                    || brief.get("venue_year").is_some_and(|v| !v.is_null())
                {
                    let venue_name = brief["venue"].as_str().unwrap_or("");
                    let year = brief.get("venue_year").cloned().unwrap_or(Value::Null);
                    let catalogue = venue::shipped_catalogue();
                    let resolved = venue::resolve_edition(
                        venue_name,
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
                    let edition = &resolved["edition"];
                    let archive_url = edition["archive"]["url"].as_str().unwrap_or("").to_string();
                    let track_key = resolved["track"].as_str().unwrap_or("");
                    let track_option = edition["tracks"][track_key]["option"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let mut venue_record = json!({
                        "edition": edition["id"],
                        "family": edition["venue"],
                        "year": edition["year"],
                        "stage": "submission",
                        "track_option": track_option,
                        "main_style_file": edition["main_style_file"],
                        "files": edition["files"],
                        "page_limit": venue_limit,
                        "submission_ready": resolved["submission_ready"],
                        "draft_label": resolved["draft_label"]
                    });
                    if !archive_url.is_empty() {
                        match fetch_pinned_archive(edition, &archive_url) {
                            Ok(verified) => {
                                let kit_dir = workdir.join("venue_kit");
                                let extracted = venue::extract_verified_kit_files(
                                    &verified, &kit_dir,
                                )
                                .map_err(|_| "research_document_venue_archive_changed".to_string());
                                match extracted {
                                    Ok(files) => {
                                        venue_record["archive_sha256"] = verified["digest"].clone();
                                        venue_record["kit_dir"] =
                                            json!(kit_dir.to_string_lossy().to_string());
                                        venue_record["extracted_files"] = json!(files);
                                    }
                                    Err(code) => return Err(fail(&record, &code)),
                                }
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
                    "You extract strictly sourced scientific facts for a CCF-A research paper dossier. \
                     Capture exact metrics (with ± std/CI where present), baseline comparisons, ablation deltas, \
                     compute/latency/memory numbers, dataset sizes, and formal assumptions. \
                     Return JSON only: {\"facts\":[{\"id\":string,\"text\":string,\"source\":string}]}. \
                     source must be one of: results, survey. Every numeral in text MUST appear verbatim in its named source.",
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
                let mut source_map = HashMap::new();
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
                        json!({"facts": parsed["facts"], "errors": errors}),
                    );
                    return Err(fail(&record, "research_document_dossier_gate"));
                }
                advance(&mut record, "dossier", json!({"facts": parsed["facts"]}));
                record["stage"] = json!("evidence");
            }
            "evidence" => {
                let facts = record["artifacts"]["dossier"]["facts"].clone();
                let parsed = session.call_json(
                    &writer,
                    "You build a rigorous CCF-A claim-to-evidence alignment table covering core mechanism, \
                     main benchmark gains, distinguishing ablations, efficiency/scaling, and scope boundaries. \
                     Return JSON only: {\"claims\":[{\"claim\":string,\"evidence\":string,\"strength\":\"strong|moderate|weak|none\"}]}. \
                     Unsupported claims must be rated none, never dropped or inflated.",
                    &format!(
                        "Idea: {}\nFacts: {}\nResults: {}",
                        serde_json::to_string(&brief["idea"]).unwrap_or_default(),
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
                        json!({"claims": claims, "errors": ["no supported claim"]}),
                    );
                    return Err(fail(&record, "research_document_evidence_gate"));
                }
                advance(&mut record, "evidence", json!({"claims": claims}));
                record["stage"] = json!("novelty");
            }
            "novelty" => {
                let neighbors = recent_neighbors(&brief);
                if neighbors.is_empty() {
                    return Err(fail(&record, "research_document_novelty_no_neighbors"));
                }
                let parsed = session.call_json(
                    &writer,
                    "You position a CCF-A paper honestly and sharply against every retrieved contemporary and seminal neighbour. \
                     Return JSON only: {\"positions\":[{\"arxiv_id\":string,\"title\":string,\"they_do\":string,\"shared_assumption\":string,\"we_add\":string,\"delta_clear\":boolean}]}. \
                     Set delta_clear=true ONLY when the difference is concrete and mechanism-level (not an A+B stitch, hyperparameter tweak, or dataset swap).",
                    &format!(
                        "Idea: {}\nNeighbours (arXiv 2025-2026 + OpenAlex landmarks/frontier): {}",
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
                        json!({"positions": parsed["positions"], "neighbors": neighbors, "errors": ["no clear delta"]}),
                    );
                    return Err(fail(&record, "research_document_novelty_gate"));
                }
                advance(
                    &mut record,
                    "novelty",
                    json!({"positions": parsed["positions"], "neighbors": neighbors}),
                );
                record["stage"] = json!("outline");
            }
            "outline" => {
                let venue_label = brief["venue_label"]
                    .as_str()
                    .unwrap_or("CCF-A Main Conference");
                let parsed = session.call_json(
                    &writer,
                    "You architect a CCF-A Oral-caliber paper outline with unified notation and an iconic Figure 1 diagram specification. \
                     Return JSON only:\n\
                     {\n\
                       \"sections\": [{\"id\": string, \"title\": string, \"takeaway\": string}],\n\
                       \"notation\": {\"symbol\": \"exact one-line definition\"},\n\
                       \"figure1_spec\": {\n\
                         \"kind\": \"paradigm_contrast\",\n\
                         \"prior_title\": \"(a) Prior Paradigm\",\n\
                         \"prior_steps\": [{\"title\": string, \"subtitle\": string, \"role\": \"input|frozen|failure\"}],\n\
                         \"failure_callout\": string,\n\
                         \"ours_title\": \"(b) Proposed Method (Ours)\",\n\
                         \"ours_steps\": [{\"title\": string, \"subtitle\": string, \"role\": \"input|novel|invariant|output\"}],\n\
                         \"invariant_callout\": string\n\
                       },\n\
                       \"figure1_caption\": string,\n\
                       \"planned_tables\": [{\"label\": string, \"caption\": string, \"section\": string}]\n\
                     }\n\
                     Rules:\n\
                     - sections MUST include abstract, introduction, related_work (either right after introduction or after experiments), method, experiments, limitations, conclusion (with abstract, introduction, method, experiments, conclusion in order).\n\
                     - Every section needs a distinct, concrete one-sentence reader takeaway.\n\
                     - figure1_spec prior_steps and ours_steps should each have 3-4 concise steps (title <= 24 chars, subtitle <= 32 chars) visually illustrating the mechanism shift.",
                    &format!(
                        "Venue: {venue_label}\nTitle: {}\nIdea: {}\nClaims: {}\nNovelty: {}",
                        brief["title"].as_str().unwrap_or(""),
                        serde_json::to_string(&brief["idea"]).unwrap_or_default(),
                        serde_json::to_string(&record["artifacts"]["evidence"]["claims"])
                            .unwrap_or_default(),
                        serde_json::to_string(&record["artifacts"]["novelty"]["positions"])
                            .unwrap_or_default()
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
                        json!({"sections": parsed["sections"], "errors": errors}),
                    );
                    return Err(fail(&record, "research_document_outline_gate"));
                }
                advance(
                    &mut record,
                    "outline",
                    json!({
                        "sections": parsed["sections"],
                        "notation": parsed.get("notation").cloned().unwrap_or_else(|| json!({})),
                        "figure1_spec": parsed.get("figure1_spec").cloned().unwrap_or(Value::Null),
                        "figure1_caption": parsed.get("figure1_caption").cloned().unwrap_or(Value::Null),
                        "planned_tables": parsed.get("planned_tables").cloned().unwrap_or_else(|| json!([]))
                    }),
                );
                record["stage"] = json!("draft");
            }
            "draft" => {
                let outline = record["artifacts"]["outline"].clone();
                let sections = outline["sections"].as_array().cloned().unwrap_or_default();
                let facts_text = extract_facts_text(&record);
                let mut corpus = facts_text.clone();
                corpus.push(sources_text.clone());
                let bib_summary = format_bib_summary(&references_bib);
                let available_labels = collect_planned_labels(&brief, &outline);

                let mut drafted: Vec<Value> = Vec::new();
                for section in &sections {
                    let sid = section["id"].as_str().unwrap_or("");
                    let title = section["title"].as_str().unwrap_or(sid);
                    let coherence = build_coherence_context(
                        &outline,
                        &record,
                        &drafted,
                        &bib_summary,
                        &available_labels,
                        sid,
                    );
                    let latex = draft_section(
                        &session,
                        &writer,
                        &brief,
                        section,
                        &facts_text,
                        &bib,
                        &corpus,
                        &coherence,
                        None,
                    );
                    let latex = match latex {
                        Ok(latex) => latex,
                        Err(code) => {
                            advance(
                                &mut record,
                                "draft",
                                json!({"sections": drafted, "errors": [code]}),
                            );
                            return Err(fail(&record, "research_document_draft_gate"));
                        }
                    };
                    drafted.push(json!({"id": sid, "title": title, "latex": latex}));
                }
                advance(&mut record, "draft", json!({"sections": drafted.clone()}));
                advance(&mut record, "draft_v0", json!({"sections": drafted}));
                record["stage"] = json!("critique");
            }
            "critique" | "revise" => {
                let current = record["artifacts"]["draft"]["sections"].clone();
                let current_rows = current.as_array().cloned().unwrap_or_default();
                let critique = critique_document(
                    &session,
                    &judge,
                    &brief,
                    &record,
                    &current_rows,
                    &references_bib,
                );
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
                    // Revert to best retained draft if a revision did not strictly decrease badness.
                    if let Some(best_draft) = record["artifacts"]
                        .get("best_draft")
                        .and_then(|v| v.get("sections"))
                        .cloned()
                    {
                        advance(&mut record, "draft", json!({"sections": best_draft}));
                    }
                    record["stage"] = json!("render");
                    save_stage(ctx, owner, &key, version, &record, job_id, claim)?;
                    continue;
                }
                advance(&mut record, "critique", critique.clone());
                advance(&mut record, "draft", json!({"sections": current.clone()}));
                advance(
                    &mut record,
                    "best_draft",
                    json!({"sections": current.clone()}),
                );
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
                    let revised = revise_sections(
                        &session,
                        &writer,
                        &brief,
                        &record,
                        &current_rows,
                        &findings,
                        &references_bib,
                        &sources_text,
                    );
                    match revised {
                        Ok(sections) => {
                            advance(&mut record, "draft", json!({"sections": sections}));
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
                let outline = record["artifacts"]["outline"].clone();
                let intake_venue = record["artifacts"]["intake"]["venue"].clone();
                let src_dir = workdir.join("src");
                let written = match write_sources(
                    &src_dir,
                    &brief,
                    &outline,
                    &intake_venue,
                    &sections,
                    &references_bib,
                ) {
                    Ok(meta) => meta,
                    Err(code) => return Err(fail(&record, &code)),
                };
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
                        let (total_pages, pdf_name) = match pdf {
                            Some((name, bytes)) => (
                                tofu_paper::pdf_text::extract_pdf_text(bytes).0,
                                name.clone(),
                            ),
                            None => (0, String::new()),
                        };
                        let log_text = read_artifact_text(&result.artifacts, ".log")
                            .or_else(|| std::fs::read_to_string(src_dir.join("main.log")).ok())
                            .unwrap_or_default();
                        let aux_text = read_artifact_text(&result.artifacts, ".aux")
                            .or_else(|| std::fs::read_to_string(src_dir.join("main.aux")).ok());
                        let blg_text = read_artifact_text(&result.artifacts, ".blg")
                            .or_else(|| std::fs::read_to_string(src_dir.join("main.blg")).ok());
                        let compile_qa = gates::parse_compile_logs(
                            &log_text,
                            aux_text.as_deref(),
                            blg_text.as_deref(),
                        );
                        let body_pages = compile_qa["body_pages"]
                            .as_u64()
                            .filter(|&p| p > 0)
                            .unwrap_or(total_pages as u64);
                        let page_limit = brief["page_limit"].as_u64().unwrap_or(0);
                        if total_pages == 0 || body_pages > page_limit {
                            advance(
                                &mut record,
                                "render",
                                json!({
                                    "ok": false,
                                    "pages": total_pages,
                                    "body_pages": body_pages,
                                    "page_limit": page_limit,
                                    "pdf": pdf_name,
                                    "compile_qa": compile_qa
                                }),
                            );
                            return Err(fail(&record, "research_document_render_page_gate"));
                        }

                        let mut embedded_fonts_ok = None;
                        let mut preview_pngs = Vec::new();
                        if let Some((_, bytes)) = pdf {
                            let delivered = workdir.join("delivered");
                            let _ = std::fs::create_dir_all(&delivered);
                            let pdf_path = delivered.join(&pdf_name);
                            let _ = std::fs::write(&pdf_path, bytes);
                            embedded_fonts_ok = check_embedded_fonts(&pdf_path);
                            preview_pngs =
                                render_pdf_previews(&pdf_path, &workdir.join("previews"));
                        }

                        advance(
                            &mut record,
                            "render",
                            json!({
                                "ok": true,
                                "pages": total_pages,
                                "body_pages": body_pages,
                                "page_limit": page_limit,
                                "pdf": pdf_name,
                                "official_venue_kit_used": written["official_venue_kit_used"],
                                "generated_figures": written["generated_figures"],
                                "figure_audit": written["figure_audit"],
                                "compile_qa": compile_qa,
                                "embedded_fonts_ok": embedded_fonts_ok,
                                "preview_pngs": preview_pngs,
                                "receipt": result.receipt
                            }),
                        );
                        record["stage"] = json!("blind");
                    }
                    Err(fault) => {
                        advance(
                            &mut record,
                            "render",
                            json!({"ok": false, "error": fault.python_text()}),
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
                let final_text = sections_text_with_refs(&final_sections, &references_bib);
                let v0_text = sections_text_with_refs(&v0_sections, &references_bib);
                let wins = blind_pair(&session, &judge, &brief, &v0_text, &final_text);
                let wins = match wins {
                    Ok(wins) => wins,
                    Err(code) => return Err(fail(&record, &code)),
                };
                advance(
                    &mut record,
                    "blind",
                    json!({
                        "final_wins_both_orders": wins.0 && wins.1,
                        "order_a_final": wins.0,
                        "order_b_final": wins.1
                    }),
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
                let text = sections_text_with_refs(&sections, &references_bib);
                let venue_label = brief["venue_label"]
                    .as_str()
                    .unwrap_or("CCF-A Main Conference");
                let mut reviews = Vec::new();
                for (role, focus) in [
                    (
                        "soundness_experiments",
                        "mathematical/algorithmic soundness, experimental fairness, contemporary baselines, distinguishing ablations, and statistical uncertainty",
                    ),
                    (
                        "novelty_positioning",
                        "mechanism-level originality, significance for a CCF-A main conference, honest positioning against 2024-2026 prior art, and absence of A+B stitching",
                    ),
                    (
                        "clarity_presentation",
                        "narrative arc from abstract through conclusion, human-reviewer readability, notation consistency, figure/table analytical clarity, and limitations honesty",
                    ),
                ] {
                    let parsed = session.call_json(
                        &judge,
                        &format!(
                            "You are a strict CCF-A Program Committee reviewer specializing in {focus}. \
                             Score strictly on 1-10 (7 = clear accept, 8+ = spotlight/oral; do not inflate). \
                             Return JSON only: {{\"overall\":int 1-10,\"scores\":{{\"novelty\":int,\"soundness\":int,\"clarity\":int,\"evidence\":int}},\"recommendation\":\"accept|borderline_accept|borderline_reject|reject\",\"strengths\":[string],\"weaknesses\":[string],\"findings\":[string]}}."
                        ),
                        &format!(
                            "Venue: {venue_label}\nTitle: {}\n--- DRAFT ---\n{text}",
                            brief["title"].as_str().unwrap_or("")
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
                        "role": role,
                        "overall": parsed["overall"],
                        "scores": parsed["scores"],
                        "recommendation": parsed["recommendation"],
                        "strengths": parsed.get("strengths").cloned().unwrap_or_else(|| json!([])),
                        "weaknesses": parsed.get("weaknesses").cloned().unwrap_or_else(|| json!([])),
                        "findings": parsed.get("findings").cloned().unwrap_or_else(|| json!([]))
                    }));
                }

                let meta = session.call_json(
                    &judge,
                    "You are the Senior Area Chair synthesizing three specialist CCF-A PC reviews. \
                     Weigh the reviews strictly without inflating scores. \
                     Return JSON only: {\"decision\":\"accept|borderline_accept|borderline_reject|reject\",\"overall\":int 1-10,\"rationale\":string,\"fatal_flaws\":[string],\"revision_plan\":[{\"section\":string,\"action\":string,\"priority\":\"critical|high|medium\"}]}.",
                    &format!(
                        "Venue: {venue_label}\nTitle: {}\nSpecialist reviews: {}",
                        brief["title"].as_str().unwrap_or(""),
                        serde_json::to_string(&reviews).unwrap_or_default()
                    ),
                    0.0,
                    JUDGE_MAX_OUTPUT,
                );
                let meta = match meta {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };

                let mean_overall = reviews
                    .iter()
                    .filter_map(|r| r["overall"].as_f64())
                    .sum::<f64>()
                    / (reviews.len().max(1) as f64);
                let mean_axis = |axis: &str| -> f64 {
                    let vals: Vec<f64> = reviews
                        .iter()
                        .filter_map(|r| r["scores"][axis].as_f64())
                        .collect();
                    if vals.is_empty() {
                        mean_overall
                    } else {
                        vals.iter().sum::<f64>() / (vals.len() as f64)
                    }
                };
                let ac_overall = meta["overall"].as_f64().unwrap_or(mean_overall);
                let latest_report = json!({
                    "reviews": reviews,
                    "decision": meta["decision"],
                    "overall": ac_overall,
                    "mean_overall": (mean_overall * 100.0).round() / 100.0,
                    "mean_scores": {
                        "novelty": (mean_axis("novelty") * 100.0).round() / 100.0,
                        "soundness": (mean_axis("soundness") * 100.0).round() / 100.0,
                        "clarity": (mean_axis("clarity") * 100.0).round() / 100.0,
                        "evidence": (mean_axis("evidence") * 100.0).round() / 100.0,
                    },
                    "rationale": meta["rationale"],
                    "area_chair": { "meta": meta }
                });

                let mut pc_history = record["artifacts"]
                    .get("pc_history")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let convergence =
                    document_engine::review_loop_convergence(&pc_history, &latest_report);
                pc_history.push(latest_report.clone());

                let mut pc_artifact = latest_report.clone();
                pc_artifact["convergence"] = convergence.clone();
                advance(&mut record, "pc_review", pc_artifact);
                advance(&mut record, "pc_history", Value::Array(pc_history));

                let plan_findings = pc_plan_to_findings(&latest_report, &sections);
                if convergence["status"] == "revise_and_rerun" && !plan_findings.is_empty() {
                    // Save best-so-far draft before targeted PC-driven revision.
                    advance(
                        &mut record,
                        "pc_best_draft",
                        json!({"sections": sections.clone()}),
                    );
                    match revise_sections(
                        &session,
                        &writer,
                        &brief,
                        &record,
                        &sections,
                        &plan_findings,
                        &references_bib,
                        &sources_text,
                    ) {
                        Ok(revised_sections) => {
                            advance(&mut record, "draft", json!({"sections": revised_sections}));
                            record["stage"] = json!("render");
                        }
                        Err(_) => {
                            // If targeted PC repair fails syntax/provenance gates, proceed with retained draft.
                            record["stage"] = json!("deliver");
                        }
                    }
                } else {
                    if convergence["status"] == "stalled_keep_best" {
                        if let Some(best) = record["artifacts"]
                            .get("pc_best_draft")
                            .and_then(|v| v.get("sections"))
                            .cloned()
                        {
                            advance(&mut record, "draft", json!({"sections": best}));
                        }
                    }
                    record["stage"] = json!("deliver");
                }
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
                let (delivered_errors, citation_audit, ablation_audit) =
                    check_deliverable(&brief, &record, &sections, &references_bib, &sources_text);
                if !delivered_errors.is_empty() {
                    advance(
                        &mut record,
                        "deliver",
                        json!({
                            "ok": false,
                            "errors": delivered_errors,
                            "citation_audit": citation_audit,
                            "ablation_audit": ablation_audit
                        }),
                    );
                    return Err(fail(&record, "research_document_deliver_gate"));
                }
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
                // Copy generated vector figure sources into delivered/figures/.
                let src_figs = src_dir.join("figures");
                if src_figs.is_dir() {
                    let dst_figs = delivered_dir.join("figures");
                    let _ = std::fs::create_dir_all(&dst_figs);
                    if let Ok(entries) = std::fs::read_dir(&src_figs) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.is_file() {
                                if let Some(name) = path.file_name() {
                                    let _ = std::fs::copy(&path, dst_figs.join(name));
                                }
                            }
                        }
                    }
                }
                // Write simulated PC review JSON & Markdown reports.
                let pc_review = &record["artifacts"]["pc_review"];
                if pc_review.is_object() {
                    let _ = std::fs::write(
                        delivered_dir.join("simulated_pc_review.json"),
                        serde_json::to_vec_pretty(pc_review).unwrap_or_default(),
                    );
                    let _ = std::fs::write(
                        delivered_dir.join("simulated_pc_review.md"),
                        render_pc_review_markdown(
                            brief["title"].as_str().unwrap_or("Untitled"),
                            brief["venue_label"].as_str().unwrap_or("CCF-A"),
                            pc_review,
                        ),
                    );
                }

                let manifest = json!({
                    "task_id": task,
                    "title": brief["title"],
                    "direction": brief["direction"],
                    "venue_label": brief["venue_label"],
                    "status": "delivered",
                    "artifacts": [
                        "main.tex",
                        "refs.bib",
                        "simulated_pc_review.json",
                        "simulated_pc_review.md"
                    ],
                    "render": record["artifacts"]["render"],
                    "blind": record["artifacts"]["blind"],
                    "pc_review": {
                        "decision": pc_review["decision"],
                        "overall": pc_review["overall"],
                        "mean_overall": pc_review["mean_overall"],
                        "convergence": pc_review["convergence"]
                    },
                    "citation_audit": citation_audit,
                    "ablation_audit": ablation_audit
                });
                let _ = std::fs::write(
                    delivered_dir.join("manifest.json"),
                    serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
                );
                advance(
                    &mut record,
                    "deliver",
                    json!({
                        "ok": true,
                        "dir": delivered_dir.to_string_lossy(),
                        "citation_audit": citation_audit,
                        "ablation_audit": ablation_audit
                    }),
                );
                record["status"] = json!("delivered");
                record["stage"] = json!("done");
            }
            _ => return Err(fail(&record, "research_document_unknown_stage")),
        }
        save_stage(ctx, owner, &key, version, &record, job_id, claim)?;
    }
}

fn fetch_pinned_archive(edition: &Value, url: &str) -> Result<Value, String> {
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
    venue::verify_pinned_archive(edition, &bytes, &final_url)
        .map_err(|_| "research_document_venue_archive_changed".to_string())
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
    let payload = json!({
        "namespace": doc_contract::NAMESPACE, "key": key, "user_id": owner,
        "value": record, "expected_version": version
    });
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

fn extract_facts_text(record: &Value) -> Vec<String> {
    record["artifacts"]["dossier"]["facts"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|f| f["text"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn format_bib_summary(references_bib: &str) -> String {
    let entries = bib_citations::collect_bib_entries(references_bib, "refs.bib");
    if entries.is_empty() {
        return parse_bib_entries(references_bib)
            .into_iter()
            .map(|(k, a, y, t)| format!("- {k}: {a} ({y}) — {t}"))
            .collect::<Vec<_>>()
            .join("\n");
    }
    entries
        .iter()
        .map(|e| {
            let key = e["key"].as_str().unwrap_or("");
            let author = e["author"].as_str().unwrap_or("");
            let year = e["year"].as_str().unwrap_or("");
            let title = e["title"].as_str().unwrap_or("");
            format!("- {key}: {author} ({year}) — {title}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_planned_labels(brief: &Value, outline: &Value) -> Vec<String> {
    let mut labels = Vec::new();
    if outline
        .get("figure1_spec")
        .is_some_and(|v| v.is_object() && v.get("kind").is_some())
    {
        labels.push("fig:overview (Figure 1 paradigm/architecture diagram)".to_string());
    }
    if brief["results_csv"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        labels.push("fig:results (main empirical chart)".to_string());
    }
    if let Some(specs) = brief["figures_spec"].as_array() {
        for (i, item) in specs.iter().enumerate() {
            let lbl = item["label"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fig:spec{}", i + 1));
            let cap = item["caption"].as_str().unwrap_or("");
            labels.push(format!("{lbl} ({cap})"));
        }
    }
    if let Some(specs) = brief["tables_spec"].as_array() {
        for item in specs {
            if let Some(lbl) = item["label"].as_str().filter(|s| !s.trim().is_empty()) {
                let cap = item["caption"].as_str().unwrap_or("");
                labels.push(format!("{lbl} ({cap})"));
            }
        }
    }
    labels
}

fn build_coherence_context(
    outline: &Value,
    record: &Value,
    drafted: &[Value],
    bib_summary: &str,
    available_labels: &[String],
    sid: &str,
) -> String {
    let mut parts = Vec::new();
    if let Some(secs) = outline["sections"].as_array() {
        let map_lines: Vec<String> = secs
            .iter()
            .map(|s| {
                format!(
                    "- {} ({}): {}",
                    s["id"].as_str().unwrap_or(""),
                    s["title"].as_str().unwrap_or(""),
                    s["takeaway"].as_str().unwrap_or("")
                )
            })
            .collect();
        parts.push(format!("## PAPER OUTLINE\n{}", map_lines.join("\n")));
    }
    if let Some(notation) = outline
        .get("notation")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        parts.push(format!(
            "## SHARED NOTATION GLOSSARY (keep symbols 100% consistent)\n{}",
            serde_json::to_string_pretty(notation).unwrap_or_default()
        ));
    }
    if !available_labels.is_empty() {
        parts.push(format!(
            "## AVAILABLE FIGURE & TABLE LABELS (reference via Figure~\\ref{{...}} / Table~\\ref{{...}})\n{}",
            available_labels.join("\n")
        ));
    }
    if matches!(sid, "introduction" | "related_work") {
        if let Some(pos) = record["artifacts"]["novelty"]["positions"].as_array() {
            if !pos.is_empty() {
                parts.push(format!(
                    "## NOVELTY POSITIONING AGAINST NAMED NEIGHBORS\n{}",
                    serde_json::to_string(pos).unwrap_or_default()
                ));
            }
        }
    }
    if matches!(
        sid,
        "abstract" | "introduction" | "experiments" | "limitations"
    ) {
        if let Some(claims) = record["artifacts"]["evidence"]["claims"].as_array() {
            if !claims.is_empty() {
                parts.push(format!(
                    "## VERIFIED CLAIM-TO-EVIDENCE TABLE\n{}",
                    serde_json::to_string(claims).unwrap_or_default()
                ));
            }
        }
    }
    // Include previously drafted Abstract and Method snippet for cross-section continuity.
    for prev_id in ["abstract", "method"] {
        if prev_id != sid {
            if let Some(prev) = drafted.iter().find(|s| s["id"].as_str() == Some(prev_id)) {
                let text = prev["latex"].as_str().unwrap_or("");
                if !text.is_empty() {
                    let snippet: String = text.chars().take(1200).collect();
                    parts.push(format!(
                        "## PREVIOUSLY DRAFTED {} (maintain strict narrative & symbol alignment)\n{}",
                        prev_id.to_uppercase(),
                        snippet
                    ));
                }
            }
        }
    }
    if !bib_summary.is_empty() {
        parts.push(format!(
            "## AVAILABLE BIBTEX CITATIONS (cite ONLY these keys via \\citep{{...}} / \\citet{{...}})\n{bib_summary}"
        ));
    }
    parts.join("\n\n")
}

fn validate_section_latex(
    sid: &str,
    latex: &str,
    bib: &HashSet<String>,
    corpus: &[String],
) -> Vec<String> {
    let mut errors = gates::latex_syntax_errors(latex);
    for err in document_engine::latex_syntax_audit(sid, latex, true) {
        if !errors.iter().any(|existing| existing == &err) {
            errors.push(err);
        }
    }
    for unsourced in gates::unsourced_numbers(latex, corpus) {
        errors.push(format!("unsourced number {unsourced}"));
    }
    for key in gates::cited_keys(latex) {
        if !bib.contains(&key) {
            errors.push(format!("citation key {key} not in references.bib"));
        }
    }
    errors.extend(writing_craft::lint_academic_prose(sid, latex));
    errors
}

#[allow(clippy::too_many_arguments)]
fn draft_section(
    session: &Session<'_>,
    writer: &str,
    brief: &Value,
    section: &Value,
    facts_text: &[String],
    bib: &HashSet<String>,
    corpus: &[String],
    coherence: &str,
    repair: Option<&[String]>,
) -> Result<String, String> {
    let sid = section["id"].as_str().unwrap_or("");
    let title = section["title"].as_str().unwrap_or(sid);
    let takeaway = section["takeaway"].as_str().unwrap_or("");
    let venue_label = brief["venue_label"].as_str().unwrap_or("");
    let blueprint = writing_craft::section_writing_blueprint(sid, venue_label);

    let mut user = format!(
        "Write the LaTeX body (no \\section heading, no markdown fences) for section \"{title}\" (id: {sid}) of the paper \"{}\".\n\
         Section takeaway: {takeaway}\n\
         Direction: {}\n\n\
         ## CCF-A WRITING BLUEPRINT\n{blueprint}\n\n\
         ## SOURCED FACTS (every quantitative numeral MUST come from these facts)\n{}\n\n\
         {coherence}\n\n\
         Hard rules:\n\
         - Escape % as \\% and _ as \\_ in prose (math mode $...$ and \\ref{{\\dots}} labels may use _).\n\
         - Every empirical number MUST trace to the Sourced Facts above; never invent numbers.\n\
         - Cite ONLY listed BibTeX keys.\n\
         - Write like a top human CCF-A author: crisp, analytical, calibrated scientific prose (NO 'In recent years' abstract openers, NO AI clichés like 'rich tapestry'/'delve into'/'seamlessly integrates', NO defensive fences outside limitations, NO universal overclaims).",
        brief["title"].as_str().unwrap_or(""),
        brief["direction"].as_str().unwrap_or(""),
        facts_text.join("\n- "),
    );
    if let Some(errors) = repair {
        user.push_str(&format!(
            "\n\n## REPAIR THESE ERRORS FROM YOUR PREVIOUS ATTEMPT\n- {}",
            errors.join("\n- ")
        ));
    }
    let (text, _) = session.call(
        writer,
        &[
            Message::text(
                Role::System,
                "You are a Best-Paper-caliber CCF-A author writing publication-ready LaTeX section bodies. Return ONLY clean LaTeX body text with no markdown code fences and no top-level \\section heading.",
            ),
            Message::text(Role::User, &user),
        ],
        0.2,
        WRITER_MAX_OUTPUT,
    )?;
    let latex = strip_leading_section(strip_markdown_fences(text.trim()));
    let errors = validate_section_latex(sid, &latex, bib, corpus);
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
            coherence,
            Some(&errors),
        )
    } else {
        Err(errors.join("; "))
    }
}

fn strip_markdown_fences(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        return after_lang.strip_suffix("```").unwrap_or(after_lang).trim();
    }
    trimmed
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
    references_bib: &str,
) -> Result<Value, String> {
    let checklist = writing_craft::ccfa_critique_checklist();
    let checklist_lines: Vec<String> = checklist
        .iter()
        .map(|(id, desc)| format!("- {id}: {desc}"))
        .collect();
    let section_ids: Vec<String> = sections
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .collect();
    let parsed = session.call_json(
        judge,
        &format!(
            "You are a strict CCF-A Program Committee reviewer critiquing a full draft before submission. \
             Evaluate every checklist item strictly and quote deciding text. \
             Return JSON only: {{\"overall\":int 1-10,\"rubric\":{{\"novelty\":int,\"soundness\":int,\"clarity\":int,\"story\":int,\"evidence\":int,\"presentation\":int}},\"checklist\":[{{\"item\":string,\"pass\":boolean,\"quote\":string}}],\"findings\":[{{\"section\":string,\"text\":string}}]}}. \
             Use EXACTLY the {} checklist items given, and bind every finding.section to one of: {}.",
            checklist.len(),
            section_ids.join(", ")
        ),
        &format!(
            "Venue: {}\nChecklist items:\n{}\nEvidence claims: {}\n--- DRAFT ---\n{}",
            brief["venue_label"].as_str().unwrap_or("CCF-A"),
            checklist_lines.join("\n"),
            serde_json::to_string(&record["artifacts"]["evidence"]["claims"]).unwrap_or_default(),
            sections_text_with_refs(sections, references_bib)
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

#[allow(clippy::too_many_arguments)]
fn revise_sections(
    session: &Session<'_>,
    writer: &str,
    brief: &Value,
    record: &Value,
    current: &[Value],
    findings: &[Value],
    references_bib: &str,
    sources_text: &str,
) -> Result<Vec<Value>, String> {
    let wanted: HashSet<String> = findings
        .iter()
        .filter_map(|f| f["section"].as_str().map(str::to_owned))
        .collect();
    let bib = gates::bib_keys(references_bib);
    let bib_summary = format_bib_summary(references_bib);
    let facts_text = extract_facts_text(record);
    let mut corpus = facts_text.clone();
    corpus.push(sources_text.to_string());
    let venue_label = brief["venue_label"].as_str().unwrap_or("");
    let notation = record["artifacts"]["outline"]
        .get("notation")
        .cloned()
        .unwrap_or_else(|| json!({}));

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
            .filter_map(|f| {
                f["text"]
                    .as_str()
                    .or_else(|| f["action"].as_str())
                    .map(str::to_owned)
            })
            .collect();
        let blueprint = writing_craft::section_writing_blueprint(&sid, venue_label);
        let revised_latex = revise_one_section(
            session,
            writer,
            section,
            &sid,
            &section_findings,
            &blueprint,
            &notation,
            &facts_text,
            &bib_summary,
            &bib,
            &corpus,
            None,
        )?;
        out.push(json!({"id": sid, "title": section["title"], "latex": revised_latex}));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn revise_one_section(
    session: &Session<'_>,
    writer: &str,
    section: &Value,
    sid: &str,
    section_findings: &[String],
    blueprint: &str,
    notation: &Value,
    facts_text: &[String],
    bib_summary: &str,
    bib: &HashSet<String>,
    corpus: &[String],
    repair: Option<&[String]>,
) -> Result<String, String> {
    let mut prompt = format!(
        "Revise section \"{}\" (id: {sid}) to resolve EVERY reviewer finding cleanly:\n- {}\n\n\
         ## CURRENT LATEX\n{}\n\n\
         ## CCF-A SECTION BLUEPRINT\n{blueprint}\n\n\
         ## SHARED NOTATION\n{}\n\n\
         ## SOURCED FACTS (never invent numbers)\n- {}\n\n\
         ## ALLOWED CITATIONS\n{bib_summary}",
        section["title"].as_str().unwrap_or(sid),
        section_findings.join("\n- "),
        section["latex"].as_str().unwrap_or(""),
        serde_json::to_string(notation).unwrap_or_default(),
        facts_text.join("\n- "),
    );
    if let Some(errs) = repair {
        prompt.push_str(&format!(
            "\n\n## FIX THESE GATE ERRORS FROM YOUR REVISION\n- {}",
            errs.join("\n- ")
        ));
    }
    let (text, _) = session.call(
        writer,
        &[
            Message::text(
                Role::System,
                "You revise one LaTeX section body for a CCF-A conference paper. Return ONLY clean LaTeX, no markdown fences, no \\section heading.",
            ),
            Message::text(Role::User, &prompt),
        ],
        0.2,
        WRITER_MAX_OUTPUT,
    )?;
    let latex = strip_leading_section(strip_markdown_fences(text.trim()));
    let errors = validate_section_latex(sid, &latex, bib, corpus);
    if errors.is_empty() {
        Ok(latex)
    } else if repair.is_none() {
        revise_one_section(
            session,
            writer,
            section,
            sid,
            section_findings,
            blueprint,
            notation,
            facts_text,
            bib_summary,
            bib,
            corpus,
            Some(&errors),
        )
    } else {
        Err(format!(
            "research_document_revise_syntax:{}",
            errors.join(";")
        ))
    }
}

fn pc_plan_to_findings(report: &Value, sections: &[Value]) -> Vec<Value> {
    let valid_ids: HashSet<String> = sections
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .collect();
    let default_target = if valid_ids.contains("experiments") {
        "experiments"
    } else if valid_ids.contains("method") {
        "method"
    } else {
        "introduction"
    };
    let mut out = Vec::new();
    if let Some(plan) = report["area_chair"]["meta"]["revision_plan"].as_array() {
        for item in plan {
            let raw_sec = item["section"].as_str().unwrap_or("").trim().to_lowercase();
            let target = if valid_ids.contains(&raw_sec) {
                raw_sec
            } else {
                default_target.to_string()
            };
            let action = item["action"].as_str().unwrap_or("").trim();
            if !action.is_empty() {
                out.push(json!({"section": target, "text": action}));
            }
        }
    }
    if out.is_empty() {
        if let Some(flaws) = report["area_chair"]["meta"]["fatal_flaws"].as_array() {
            for flaw in flaws {
                if let Some(s) = flaw.as_str().filter(|s| !s.trim().is_empty()) {
                    out.push(json!({"section": default_target, "text": s}));
                }
            }
        }
    }
    out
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

fn sections_text_with_refs(sections: &[Value], references_bib: &str) -> String {
    let mut text = sections_text(sections);
    let summary = format_bib_summary(references_bib);
    if !summary.is_empty() {
        text.push_str("\n\n### References\n");
        text.push_str(&summary);
    }
    text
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
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1) Recent 2025-2026 arXiv submissions.
    let wire = terms.join(" AND ");
    let url = format!(
        "https://export.arxiv.org/api/query?search_query={}&start=0&max_results=10&sortBy=submittedDate&sortOrder=descending",
        super::research_ideate::percent_encode(&wire)
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    if let Ok(response) = agent.get(&url).call() {
        use std::io::Read;
        let mut body = String::new();
        let _ = response
            .into_reader()
            .take(1024 * 1024)
            .read_to_string(&mut body);
        for paper in super::research_ideate::parse_atom(&body) {
            if let Some(id) = paper["arxiv_id"].as_str() {
                if id.len() >= 4
                    && id[..4].chars().all(|c| c.is_ascii_digit())
                    && &id[..4] >= "2501"
                    && seen.insert(id.to_string())
                {
                    out.push(paper);
                    if out.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }

    // 2) OpenAlex frontier + high-citation landmarks (covers non-arXiv CCF-A venues & adds citations/venues).
    for paper in super::research_discovery_search::openalex_search(direction, 8, true) {
        if out.len() >= 8 {
            break;
        }
        let aid = paper["arxiv_id"].as_str().unwrap_or("").to_string();
        let title = paper["title"].as_str().unwrap_or("").to_string();
        let dedup_key = if !aid.is_empty() {
            aid.clone()
        } else {
            format!("title:{}", title.to_lowercase())
        };
        if title.is_empty() || !seen.insert(dedup_key) {
            continue;
        }
        out.push(json!({
            "arxiv_id": aid,
            "title": title,
            "summary": paper["abstract"],
            "venue": paper["venue"],
            "year": paper["year"],
            "citation_count": paper["citation_count"]
        }));
    }

    out
}

fn write_sources(
    src_dir: &Path,
    brief: &Value,
    outline: &Value,
    intake_venue: &Value,
    sections: &[Value],
    references_bib: &str,
) -> Result<Value, String> {
    std::fs::create_dir_all(src_dir).map_err(|_| "research_document_write_failed".to_string())?;
    let figures_dir = src_dir.join("figures");
    std::fs::create_dir_all(&figures_dir)
        .map_err(|_| "research_document_write_failed".to_string())?;

    let palette = PalettePreset::from_name(brief["palette"].as_str());
    let mut generated_figures: Vec<(String, String)> = Vec::new();
    let mut section_floats: HashMap<String, Vec<String>> = HashMap::new();

    // 1) Iconic Figure 1 anchored in Introduction from outline.figure1_spec.
    if let Some(fig1_spec) = outline.get("figure1_spec").filter(|v| v.is_object()) {
        if let Ok(tex) = figures::render_figure_spec_json(fig1_spec) {
            let fname = "fig_overview.tex".to_string();
            let _ = std::fs::write(figures_dir.join(&fname), &tex);
            generated_figures.push((fname.clone(), tex));
            let cap = outline["figure1_caption"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(
                    "Overview of our proposed mechanism contrasted against existing paradigms.",
                )
                .replace(['{', '}', '\\'], "");
            section_floats
                .entry("introduction".to_string())
                .or_default()
                .push(format!(
                    "\\begin{{figure*}}[t]\n\\centering\n\\input{{figures/{fname}}}\n\\caption{{{cap}}}\n\\label{{fig:overview}}\n\\end{{figure*}}\n"
                ));
        }
    }

    // 2) Explicit typed figures_spec entries.
    if let Some(specs) = brief["figures_spec"].as_array() {
        for (idx, item) in specs.iter().enumerate() {
            let spec_val = item.get("spec").unwrap_or(item);
            if let Ok(tex) = figures::render_figure_spec_json(spec_val) {
                let raw_name = item["filename"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("fig_spec_{}.tex", idx + 1));
                let safe_name = raw_name
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    .collect::<String>();
                let fname = if safe_name.ends_with(".tex") {
                    safe_name
                } else {
                    format!("{safe_name}.tex")
                };
                let _ = std::fs::write(figures_dir.join(&fname), &tex);
                generated_figures.push((fname.clone(), tex));
                let env = if item["wide"].as_bool().unwrap_or(false) {
                    "figure*"
                } else {
                    "figure"
                };
                let lbl = item["label"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("fig:spec{}", idx + 1));
                let cap = item["caption"]
                    .as_str()
                    .unwrap_or("Experimental results.")
                    .replace(['{', '}', '\\'], "");
                let target_sec = item["section"]
                    .as_str()
                    .unwrap_or("experiments")
                    .to_string();
                section_floats
                    .entry(target_sec)
                    .or_default()
                    .push(format!(
                        "\\begin{{{env}}}[t]\n\\centering\n\\input{{figures/{fname}}}\n\\caption{{{cap}}}\n\\label{{{lbl}}}\n\\end{{{env}}}\n"
                    ));
            }
        }
    }

    // 3) Auto-rendered results CSV chart (publication-grade multi-series / bar).
    if let Some(csv_text) = brief["results_csv"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        let chart = figures::render_csv_auto_figure(csv_text, "x", "y").or_else(|| {
            let rows = gates::parse_xy_csv(csv_text);
            if rows.len() >= 2 {
                Some(gates::tikz_chart(&rows, "x", "y"))
            } else {
                None
            }
        });
        if let Some(tex) = chart {
            let fname = "fig_results.tex".to_string();
            let _ = std::fs::write(figures_dir.join(&fname), &tex);
            generated_figures.push((fname.clone(), tex));
            let cap = brief["figure_caption"]
                .as_str()
                .unwrap_or("Main quantitative results.")
                .replace(['{', '}', '\\'], "");
            section_floats
                .entry("experiments".to_string())
                .or_default()
                .push(format!(
                    "\\begin{{figure}}[t]\n\\centering\n\\input{{figures/{fname}}}\n\\caption{{{cap}}}\n\\label{{fig:results}}\n\\end{{figure}}\n"
                ));
        }
    }

    // 4) Structured booktabs tables_spec entries.
    if let Some(tables) = brief["tables_spec"].as_array() {
        for item in tables {
            if let Ok(spec) = serde_json::from_value::<figures::TableSpec>(item.clone()) {
                let target_sec = item["section"]
                    .as_str()
                    .unwrap_or("experiments")
                    .to_string();
                let tex = figures::render_booktabs_table_tex(&spec);
                section_floats.entry(target_sec).or_default().push(tex);
            }
        }
    }

    let figure_audit = document_engine::pgfplots_figure_quality_audit(&generated_figures);

    // Assemble abstract & section body cleanly.
    let mut abstract_text = String::new();
    let mut body = String::new();
    for section in sections {
        let sid = section["id"].as_str().unwrap_or("");
        let sec_title = section["title"].as_str().unwrap_or(sid);
        let latex = section["latex"].as_str().unwrap_or("");
        if sid == "abstract" {
            abstract_text = latex.to_string();
        } else {
            body.push_str(&format!(
                "\\section{{{sec_title}}}\n\\label{{sec:{sid}}}\n{latex}\n\n"
            ));
            if let Some(floats) = section_floats.get(sid) {
                for fl in floats {
                    body.push_str(fl);
                    body.push('\n');
                }
            }
        }
    }

    let title = brief["title"]
        .as_str()
        .unwrap_or("Untitled")
        .replace(['{', '}'], "");
    let authors = "Anonymous Authors";
    let extra_preamble = figures::figure_preamble_packages(palette);

    // Use verified official venue kit if extracted at intake; else publication-grade CCF-A fallback.
    let mut official_venue_kit_used = false;
    let main_tex = if let (Some(family), Some(kit_dir_str)) = (
        intake_venue["family"].as_str(),
        intake_venue["kit_dir"].as_str(),
    ) {
        let kit_dir = Path::new(kit_dir_str);
        if kit_dir.is_dir() && copy_dir_recursive(kit_dir, src_dir).is_ok() {
            match venue::frame_main_tex(
                family,
                intake_venue,
                &title,
                authors,
                &abstract_text,
                &body,
                "refs",
                &extra_preamble,
            ) {
                Ok(framed) => {
                    official_venue_kit_used = true;
                    framed
                }
                Err(_) => fallback_framed_tex(
                    brief,
                    &title,
                    authors,
                    &abstract_text,
                    &body,
                    references_bib,
                    &extra_preamble,
                ),
            }
        } else {
            fallback_framed_tex(
                brief,
                &title,
                authors,
                &abstract_text,
                &body,
                references_bib,
                &extra_preamble,
            )
        }
    } else {
        fallback_framed_tex(
            brief,
            &title,
            authors,
            &abstract_text,
            &body,
            references_bib,
            &extra_preamble,
        )
    };

    std::fs::write(src_dir.join("main.tex"), main_tex)
        .map_err(|_| "research_document_write_failed".to_string())?;
    std::fs::write(src_dir.join("refs.bib"), references_bib)
        .map_err(|_| "research_document_write_failed".to_string())?;

    Ok(json!({
        "official_venue_kit_used": official_venue_kit_used,
        "generated_figures": generated_figures.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "figure_audit": figure_audit
    }))
}

fn fallback_framed_tex(
    brief: &Value,
    title: &str,
    authors: &str,
    abstract_text: &str,
    body: &str,
    references_bib: &str,
    extra_preamble: &str,
) -> String {
    let venue_label = brief["venue_label"]
        .as_str()
        .unwrap_or("CCF-A Conference Submission");
    let lower_v = venue_label.to_lowercase();
    let two_column =
        !(lower_v.contains("neurips") || lower_v.contains("iclr") || lower_v.contains("colm"));
    let mut bib_block = String::from("\\begin{thebibliography}{99}\n\\small\n");
    let collected = bib_citations::collect_bib_entries(references_bib, "refs.bib");
    if !collected.is_empty() {
        for e in collected {
            let key = e["key"].as_str().unwrap_or("");
            let a = figures::tex_escape(e["author"].as_str().unwrap_or(""));
            let y = figures::tex_escape(e["year"].as_str().unwrap_or(""));
            let t = figures::tex_escape(e["title"].as_str().unwrap_or(""));
            if !key.is_empty() {
                bib_block.push_str(&format!("\\bibitem{{{key}}} {a}. {t}. {y}.\n"));
            }
        }
    } else {
        for (key, a, y, t) in parse_bib_entries(references_bib) {
            bib_block.push_str(&format!(
                "\\bibitem{{{key}}} {}. {}. {}.\n",
                figures::tex_escape(&a),
                figures::tex_escape(&t),
                figures::tex_escape(&y)
            ));
        }
    }
    bib_block.push_str("\\end{thebibliography}");
    venue::frame_fallback_ccfa_tex(
        venue_label,
        title,
        authors,
        abstract_text,
        body,
        &bib_block,
        extra_preamble,
        two_column,
    )
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if path.is_file() {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn read_artifact_text(artifacts: &[(String, Vec<u8>)], ext: &str) -> Option<String> {
    artifacts
        .iter()
        .find(|(name, _)| name.ends_with(ext))
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
}

fn check_embedded_fonts(pdf_path: &Path) -> Option<bool> {
    let output = std::process::Command::new("pdffonts")
        .arg(pdf_path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut saw_font = false;
    for line in stdout.lines().skip(2) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 {
            saw_font = true;
            // Column layout: name type encoding emb sub uni ...
            // Find the emb/sub pair (yes/no tokens).
            if let Some(pos) = cols
                .windows(2)
                .position(|w| (w[0] == "yes" || w[0] == "no") && (w[1] == "yes" || w[1] == "no"))
            {
                if cols[pos] != "yes" {
                    return Some(false);
                }
            }
        }
    }
    Some(saw_font)
}

fn render_pdf_previews(pdf_path: &Path, out_dir: &Path) -> Vec<String> {
    let _ = std::fs::create_dir_all(out_dir);
    let prefix = out_dir.join("page");
    let ok = std::process::Command::new("pdftoppm")
        .args(["-png", "-r", "150"])
        .arg(pdf_path)
        .arg(&prefix)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Vec::new();
    }
    let mut pngs: Vec<String> = std::fs::read_dir(out_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "png"))
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    pngs.sort();
    pngs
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

/// Strictly style-blind pairwise A/B judge (honoring docs/PAPER_STYLE_EVIDENCE.md:
/// receives ONLY title, direction, venue, and candidate texts — ZERO lint/checklist rules).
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
    let a = ask("A", v0_text, "B", final_text)?;
    let b = ask("A", final_text, "B", v0_text)?;
    Ok((a == "B", b == "A"))
}

fn verify_one_citation_online(entry: &Value) -> Value {
    let title = entry["title"].as_str().unwrap_or("").trim();
    let doi = entry["doi"].as_str().unwrap_or("").trim();
    let key = entry["key"].as_str().unwrap_or("");
    if title.is_empty() && doi.is_empty() {
        return json!({"key": key, "status": "unverified", "reason": "missing title and doi"});
    }

    // 1) OpenAlex lookup (fast, free, high coverage).
    if !title.is_empty() {
        let oa_url = format!(
            "https://api.openalex.org/works?search={}&per-page=5&select=id,doi,display_name,publication_year,authorships,primary_location,is_retracted",
            super::research_ideate::percent_encode(title)
        );
        if let Some(data) = super::research_ideate::http_get_json(&oa_url) {
            if let Ok(res) = bib_citations::select_and_classify_openalex_results(&json!({
                "entry": entry, "data": data
            })) {
                if matches!(res["status"].as_str(), Some("verified") | Some("warning")) {
                    return res;
                }
            }
        }
    }

    // 2) Crossref fallback (DOI or title query).
    let cr_url = if !doi.is_empty() {
        format!(
            "https://api.crossref.org/works/{}",
            super::research_ideate::percent_encode(doi)
        )
    } else {
        format!(
            "https://api.crossref.org/works?query.bibliographic={}&rows=5",
            super::research_ideate::percent_encode(title)
        )
    };
    if let Some(data) = super::research_ideate::http_get_json(&cr_url) {
        if let Ok(res) = bib_citations::select_and_classify_crossref_items(&json!({
            "entry": entry, "data": data, "by_doi": !doi.is_empty()
        })) {
            if !res.is_null() {
                return res;
            }
        }
    }

    // 3) arXiv Atom fallback for recent preprints.
    if !title.is_empty() {
        let wire = format!("ti:\"{}\"", title.replace('"', " "));
        let url = format!(
            "https://export.arxiv.org/api/query?search_query={}&start=0&max_results=5",
            super::research_ideate::percent_encode(&wire)
        );
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(15))
            .build();
        if let Ok(resp) = agent.get(&url).call() {
            use std::io::Read;
            let mut xml = String::new();
            let _ = resp.into_reader().take(512 * 1024).read_to_string(&mut xml);
            if let Ok(res) = bib_citations::parse_arxiv_verify_atom(&json!({
                "xml": xml, "entry": entry
            })) {
                if !res.is_null() {
                    return res;
                }
            }
        }
    }

    json!({"key": key, "status": "unverified", "source": "openalex+crossref+arxiv"})
}

fn check_deliverable(
    brief: &Value,
    record: &Value,
    sections: &[Value],
    references_bib: &str,
    sources_text: &str,
) -> (Vec<String>, Value, Value) {
    let mut errors = Vec::new();
    let full_text = sections_text(sections);
    let bib = gates::bib_keys(references_bib);
    let cited = gates::cited_keys(&full_text);
    for key in &cited {
        if !bib.contains(key) {
            errors.push(format!("citation {key} missing from references.bib"));
        }
    }

    let entries = bib_citations::collect_bib_entries(references_bib, "refs.bib");
    let mut by_key: HashMap<String, Value> = HashMap::new();
    if !entries.is_empty() {
        for e in entries {
            let key = e["key"].as_str().unwrap_or("").to_string();
            let author = e["author"].as_str().unwrap_or("");
            let year = e["year"].as_str().unwrap_or("");
            let title = e["title"].as_str().unwrap_or("");
            if author.is_empty() || year.is_empty() || title.is_empty() {
                errors.push(format!(
                    "references.bib entry {key} lacks author/year/title"
                ));
            }
            if !key.is_empty() {
                by_key.insert(key, e);
            }
        }
    } else {
        for (key, authors, year, title) in parse_bib_entries(references_bib) {
            if authors.is_empty() || year.is_empty() || title.is_empty() {
                errors.push(format!(
                    "references.bib entry {key} lacks author/year/title"
                ));
            }
        }
    }

    // LaTeX-aware numeric provenance check across the full manuscript.
    let mut corpus = extract_facts_text(record);
    corpus.push(sources_text.to_string());
    let unsourced = gates::unsourced_numbers(&full_text, &corpus);
    if !unsourced.is_empty() {
        errors.push(format!(
            "unsourced numbers in deliverable: {:?}",
            unsourced.iter().take(8).collect::<Vec<_>>()
        ));
    }

    // Promise-to-table & ablation completeness audit when required_arms specified.
    let required_arms: Vec<String> = brief["required_arms"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut sec_map = serde_json::Map::new();
    for s in sections {
        if let (Some(id), Some(tex)) = (s["id"].as_str(), s["latex"].as_str()) {
            sec_map.insert(id.to_string(), json!(tex));
        }
    }
    let ablation_audit = document_engine::promise_table_ablation_audit(&sec_map, &required_arms);
    if ablation_audit["passed"] == false {
        if let Some(errs) = ablation_audit["errors"].as_array() {
            for e in errs {
                if let Some(msg) = e.as_str() {
                    errors.push(msg.to_string());
                }
            }
        }
    }

    // Public scholarly citation verification (OpenAlex -> Crossref -> arXiv) for cited entries.
    let verify_online = brief["verify_citations_online"].as_bool().unwrap_or(true);
    let mut citation_rows = Vec::new();
    if verify_online {
        let mut verified_count = 0usize;
        let mut unverified_keys = Vec::new();
        for key in cited.iter().take(40) {
            if let Some(entry) = by_key.get(key) {
                let row = verify_one_citation_online(entry);
                let status = row["status"].as_str().unwrap_or("unverified");
                if matches!(status, "verified" | "warning") {
                    verified_count += 1;
                } else {
                    unverified_keys.push(key.clone());
                }
                citation_rows.push(row);
            }
        }
        // Only hard-fail when online verification reached APIs (at least one verified) AND
        // another cited entry clearly failed verification, preventing offline false positives.
        if verified_count > 0 && !unverified_keys.is_empty() {
            errors.push(format!(
                "cited bibliography entries failed public scholarly verification: {unverified_keys:?}"
            ));
        }
    }
    let citation_audit = json!({
        "online_enabled": verify_online,
        "checked": citation_rows.len(),
        "rows": citation_rows
    });

    let _digest = format!("{:x}", Sha256::digest(full_text.as_bytes()));
    (errors, citation_audit, ablation_audit)
}

fn render_pc_review_markdown(title: &str, venue_label: &str, report: &Value) -> String {
    let mut out = format!(
        "# Simulated CCF-A Program Committee Review\n\n\
         - **Paper:** {title}\n\
         - **Target Venue:** {venue_label}\n\
         - **Area Chair Decision:** `{}` (AC Overall: {}/10, Reviewer Mean: {}/10)\n\
         - **Convergence Status:** `{}`\n\n",
        report["decision"].as_str().unwrap_or("unknown"),
        report["overall"],
        report["mean_overall"],
        report["convergence"]["status"]
            .as_str()
            .unwrap_or("unknown")
    );
    if let Some(rationale) = report["rationale"].as_str() {
        out.push_str(&format!(
            "## Senior Area Chair Meta-Review\n\n{rationale}\n\n"
        ));
    }
    if let Some(reviews) = report["reviews"].as_array() {
        out.push_str("## Specialist Reviews\n\n");
        for (i, r) in reviews.iter().enumerate() {
            out.push_str(&format!(
                "### Reviewer {} ({}) — Overall: {}/10 ({})\n\n",
                i + 1,
                r["role"].as_str().unwrap_or("reviewer"),
                r["overall"],
                r["recommendation"].as_str().unwrap_or("")
            ));
            if let Some(findings) = r["findings"].as_array() {
                for f in findings {
                    if let Some(s) = f.as_str() {
                        out.push_str(&format!("- {s}\n"));
                    }
                }
            }
            out.push('\n');
        }
    }
    out
}
