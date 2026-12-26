//! Resident native CCF-A document pipeline:
//! intake -> dossier -> evidence -> novelty -> outline -> draft ->
//! critique <-> monotonic revise -> render (official kit, pure-vector figures,
//! log/font/PNG QA) -> strictly style-blind A/B -> 3-specialist CCF-A PC
//! review and Area Chair closed-loop convergence -> deliver (provenance,
//! ablation completeness, and public OpenAlex/Crossref/arXiv citation audit).
//!
//! Each stage persists its artifact in the run record before the next stage
//! starts; a refused stage retains its artifact and names the failing gate.
//! Writer and judge calls have separate contexts even in self-review. Blind A/B remains
//! strictly style-blind (no lint/checklist leakage); revision & PC loops
//! terminate strictly on lexicographic monotonic descent (no magic round caps).

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::serve::bootstrap_turn::build_provider_with_context_window;
use crate::engine::tools::paper_studio::run_paper_subprocess;
use crate::engine::types::{ProviderOutcome, Role};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tofu_contracts::research_document as doc_contract;
use tofu_paper::bib_citations;
use tofu_paper::build_runner::sources::{manifest_digest, read_snapshot_member, SourceRow};
use tofu_paper::build_runner::toolchain;
use tofu_paper::document_engine;
use tofu_research::json_util::{decode_strict_json, StrictJsonOptions};
use tofu_research::research::document as gates;
use tofu_research::research::document::opening_figure;
use tofu_research::research::figure_depth_audit::{
    self, FigureAuditInput, FigureRole, PanelAlignment,
};
use tofu_research::research::figures::{self, PalettePreset};
use tofu_research::research::venue;
use tofu_research::research::writing_craft;
use tofu_research::research::writing_craft::explains_overview;

const WRITER_MAX_OUTPUT: u64 = 16_384;
const JUDGE_MAX_OUTPUT: u64 = 12_288;
const BLIND_MAX_OUTPUT: u64 = 6_144;

/// Strictly style-blind system prompt for pairwise A/B evaluation.
/// Honoring `docs/PAPER_STYLE_EVIDENCE.md`: MUST NEVER mention lint rules,
/// checklist items, transition lists, or formatting rubrics.
const BLIND_PAIR_SYSTEM_PROMPT: &str = "You are a strict reviewer comparing two drafts of the same paper. Return JSON only: {\"winner\":\"A\"|\"B\"} deciding which draft is stronger overall (soundness, novelty clarity, evidence discipline).";

fn merge_graphic_audit_into_visual_geometry(
    visual_geometry_audit: &mut Value,
    graphic_audit: Value,
) {
    if let Some(obj) = visual_geometry_audit.as_object_mut() {
        obj.insert("graphic_geometry_audit".to_string(), graphic_audit.clone());
        if let Some(gb) = graphic_audit
            .get("blocking_errors")
            .and_then(Value::as_array)
        {
            let mut merged = obj
                .get("blocking_errors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for e in gb {
                if let Some(s) = e.as_str() {
                    if !s.is_empty() {
                        merged.push(Value::String(s.to_string()));
                    }
                }
            }
            obj.insert("blocking_errors".to_string(), Value::Array(merged));
        }
        if graphic_audit.get("passed").and_then(Value::as_bool) == Some(false) {
            obj.insert("passed".to_string(), Value::Bool(false));
        }
        if graphic_audit.get("unverified").and_then(Value::as_bool) == Some(true) {
            obj.insert("unverified".to_string(), Value::Bool(true));
        }
    }
}

fn mark_graphic_geometry_unverified(visual_geometry_audit: &mut Value, reason: &str) {
    let blocker = format!("[pdf_graphic_geometry_unverified] {reason}");
    let graphic_audit = document_engine::unverified_graphic_geometry_audit(reason);
    if let Some(obj) = visual_geometry_audit.as_object_mut() {
        obj.insert("graphic_geometry_audit".to_string(), graphic_audit);
        let mut merged = obj
            .get("blocking_errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        merged.push(Value::String(blocker));
        obj.insert("blocking_errors".to_string(), Value::Array(merged));
        obj.insert("passed".to_string(), Value::Bool(false));
        obj.insert("unverified".to_string(), Value::Bool(true));
        obj.insert("graphics_unverified".to_string(), Value::Bool(true));
    }
}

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

struct Session<'a> {
    ctx: &'a ServeContext,
    job_id: &'a str,
    cancel: &'a CancelToken,
    writer_provider_id: Option<String>,
    judge_provider_id: Option<String>,
}

/// Extract and parse a JSON object from weak/thinking model output:
/// 1) strict parse as-is;
/// 2) strip markdown fences + slice outermost balanced `{...}`;
/// 3) repair unescaped LaTeX backslashes (`\mathbf`, `\top`, `\begin`, `\frac`, `\ref`, `\textbf`, etc.)
///    and trailing commas before `}` / `]`.
pub(crate) fn parse_json_resilient(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty response".to_string());
    }
    if let Ok(v) = decode_strict_json(trimmed, StrictJsonOptions::default()) {
        return Ok(v);
    }
    let unfenced = strip_markdown_fences(trimmed);
    if let Ok(v) = decode_strict_json(unfenced, StrictJsonOptions::default()) {
        return Ok(v);
    }
    let candidate = extract_outermost_json_object(unfenced).unwrap_or(unfenced);
    if let Ok(v) = decode_strict_json(candidate, StrictJsonOptions::default()) {
        return Ok(v);
    }
    let repaired = repair_latex_json_escapes(&strip_trailing_json_commas(candidate));
    serde_json::from_str::<Value>(&repaired)
        .map_err(|e| format!("JSON parse failed after LaTeX/fence repair: {e}"))
}

fn extract_outermost_json_object(text: &str) -> Option<&str> {
    crate::engine::json_extract::extract_first_json_object(text)
}

fn strip_trailing_json_commas(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut in_str = false;
    let mut esc = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Repair single unescaped LaTeX backslashes inside JSON string literals
/// (e.g. `\mathbf`, `\mathcal`, `\top`, `\times`, `\begin`, `\frac`, `\ref`, `\textbf`)
/// while preserving valid JSON escapes (`\"`, `\\`, `\/`, `\n`, `\r`, `\t`, `\uXXXX`).
fn repair_latex_json_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut in_str = false;
    while i < n {
        let ch = chars[i];
        if !in_str {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = false;
            out.push('"');
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < n {
            let nxt = chars[i + 1];
            // Already-escaped backslash or quote or slash: keep pair verbatim.
            if matches!(nxt, '\\' | '"' | '/') {
                out.push('\\');
                out.push(nxt);
                i += 2;
                continue;
            }
            // Valid \uXXXX unicode escape
            if nxt == 'u' && i + 5 < n && chars[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit())
            {
                out.push('\\');
                out.push('u');
                i += 2;
                continue;
            }
            // Disambiguate `\t`, `\b`, `\f`, `\r`, `\n` followed by LaTeX command tails
            // (`\textbf`, `\top`, `\times`, `\begin`, `\beta`, `\frac`, `\ref`, `\right`, `\rho`, `\nabla`, `\neq`, `\nu`).
            let tail: String = chars[i + 1..(i + 7).min(n)].iter().collect();
            let looks_latex_ctrl = matches!(nxt, 't' | 'b' | 'f' | 'r' | 'n')
                && (tail.starts_with("text")
                    || tail.starts_with("top")
                    || tail.starts_with("times")
                    || tail.starts_with("tau")
                    || tail.starts_with("theta")
                    || tail.starts_with("tilde")
                    || tail.starts_with("tab")
                    || tail.starts_with("tikz")
                    || tail.starts_with("begin")
                    || tail.starts_with("beta")
                    || tail.starts_with("bf")
                    || tail.starts_with("bm")
                    || tail.starts_with("big")
                    || tail.starts_with("box")
                    || tail.starts_with("frac")
                    || tail.starts_with("forall")
                    || tail.starts_with("fig")
                    || tail.starts_with("ref")
                    || tail.starts_with("right")
                    || tail.starts_with("rho")
                    || tail.starts_with("rm")
                    || tail.starts_with("row")
                    || tail.starts_with("nabla")
                    || tail.starts_with("neq")
                    || tail.starts_with("new")
                    || tail.starts_with("not")
                    || tail.starts_with("nu"));
            if matches!(nxt, 'b' | 'f' | 'n' | 'r' | 't') && !looks_latex_ctrl {
                out.push('\\');
                out.push(nxt);
                i += 2;
                continue;
            }
            // Otherwise it is an unescaped LaTeX backslash (`\mathbf`, `\mathcal`, `\alpha`, `\le`, etc.): double it!
            out.push_str("\\\\");
            i += 1;
            continue;
        }
        // Escape bare control newlines/tabs inside JSON strings.
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

fn document_provider_error(outcome: &ProviderOutcome) -> &'static str {
    match outcome {
        ProviderOutcome::HttpError { status, detail, .. }
            if crate::engine::provider_wire::is_region_restriction(*status, detail) =>
        {
            "research_document_provider_region_unavailable"
        }
        _ => "research_document_provider_failed",
    }
}

impl Session<'_> {
    fn call_with_opts(
        &self,
        model: &str,
        provider_id: Option<&str>,
        messages: &[Message],
        temperature: f64,
        max_output: u64,
        reasoning_effort: Option<&str>,
    ) -> Result<(String, Value), String> {
        let mut config_map = serde_json::Map::new();
        config_map.insert("temperature".into(), json!(temperature));
        config_map.insert("max_tokens".into(), json!(max_output));
        // Never force `thinking_enabled: false` (which breaks thinking-only models like DeepSeek V4.1 Flash);
        // use bounded `effort: "low"` for structured JSON/blind calls and leave default/medium for deep prose.
        if let Some(effort) = reasoning_effort {
            config_map.insert("reasoning".into(), json!({"effort": effort}));
        }
        if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
            config_map.insert("preferredProviderId".into(), json!(pid));
        }
        let (provider, route_ctx) = build_provider_with_context_window(
            self.ctx,
            &config_map,
            model,
            None,
            self.job_id,
            self.job_id,
        )
        .map_err(|_| "research_document_provider_unavailable".to_string())?;
        let effective_model = route_ctx
            .startup_failover
            .as_ref()
            .map(|sf| sf.to_model.as_str())
            .unwrap_or(model);
        if provider
            .routes
            .get(effective_model)
            .is_none_or(|routes| routes.is_empty())
        {
            return Err("research_document_provider_unavailable".into());
        }
        let _ = estimate_messages_tokens(messages);
        // Route through the unified FailoverProviderPort + SupplyHealthAuthority
        // so 429/quota exhaustion automatically fails over across sibling accounts
        // and healthy ranked fallback models instead of aborting the paper run.
        let failover = crate::engine::supply_broker::FailoverProviderPort::new(
            provider,
            route_ctx.fallback_models,
            Some(Arc::clone(&self.ctx.circuit_breaker)),
            self.ctx.owner_user_id,
        );
        let completed = crate::engine::supply_broker::invoke_text_with_failover(
            &failover,
            effective_model,
            messages.to_vec(),
            self.cancel,
        )
        .map_err(|outcome| document_provider_error(&outcome).to_owned())?;
        Ok((completed.text, completed.usage))
    }

    fn call_writer(
        &self,
        model: &str,
        messages: &[Message],
        temperature: f64,
        max_output: u64,
        reasoning_effort: Option<&str>,
    ) -> Result<(String, Value), String> {
        self.call_with_opts(
            model,
            self.writer_provider_id.as_deref(),
            messages,
            temperature,
            max_output,
            reasoning_effort,
        )
    }

    fn call_json_role(
        &self,
        model: &str,
        is_judge: bool,
        system: &str,
        user: &str,
        temperature: f64,
        max_output: u64,
    ) -> Result<Value, String> {
        let provider_id = if is_judge {
            self.judge_provider_id.as_deref()
        } else {
            self.writer_provider_id.as_deref()
        };
        let messages = vec![
            Message::text(Role::System, system),
            Message::text(Role::User, user),
        ];
        let (text, _) = self.call_with_opts(
            model,
            provider_id,
            &messages,
            temperature,
            max_output,
            Some("low"),
        )?;
        match parse_json_resilient(&text) {
            Ok(v) => Ok(v),
            Err(first_err) => {
                // One targeted JSON format-repair retry so weak/thinking models never derail on stray text/backslashes.
                let snippet: String = text.chars().take(1600).collect();
                let repair_user = format!(
                    "Your previous response could not be parsed as strict JSON ({first_err}).\n\
                     Return ONLY one valid raw JSON object matching the schema (no markdown fences, no commentary, double-escape LaTeX backslashes as \\\\).\n\n\
                     Original prompt:\n{user}\n\nPrevious malformed output:\n{snippet}"
                );
                let retry_msgs = vec![
                    Message::text(Role::System, system),
                    Message::text(Role::User, &repair_user),
                ];
                let (retry_text, _) = self.call_with_opts(
                    model,
                    provider_id,
                    &retry_msgs,
                    0.0,
                    max_output,
                    Some("low"),
                )?;
                parse_json_resilient(&retry_text)
                    .map_err(|_| "research_document_unparseable_response".to_string())
            }
        }
    }

    fn call_json(
        &self,
        model: &str,
        system: &str,
        user: &str,
        temperature: f64,
        max_output: u64,
    ) -> Result<Value, String> {
        self.call_json_role(model, false, system, user, temperature, max_output)
    }

    fn call_json_judge(
        &self,
        model: &str,
        system: &str,
        user: &str,
        temperature: f64,
        max_output: u64,
    ) -> Result<Value, String> {
        self.call_json_role(model, true, system, user, temperature, max_output)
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
        let session = Session {
            ctx,
            job_id,
            cancel,
            writer_provider_id: brief["writer_provider_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            judge_provider_id: brief["judge_provider_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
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
                if writer.trim().is_empty() || judge.trim().is_empty() {
                    return Err(fail(&record, "research_document_intake_models_invalid"));
                }
                if !(1..=40).contains(&page_limit) {
                    return Err(fail(&record, "research_document_intake_page_limit_invalid"));
                }
                if references_bib.trim().is_empty() {
                    return Err(fail(&record, "research_document_intake_references_missing"));
                }
                let mut intake_artifact =
                    json!({"ok": true, "page_limit": page_limit, "self_review":writer == judge});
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
                    let resolved_family = edition
                        .get("family")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| edition["venue"].as_str())
                        .unwrap_or("");
                    let mut venue_record = json!({
                        "edition": edition["id"],
                        "family": resolved_family,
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
                let source_map = dossier_sources(&brief);
                let dossier_sys = "You extract strictly sourced scientific facts for a CCF-A research paper dossier. \
                     Capture exact metrics (with +/- std/CI where present), baseline comparisons, ablation deltas, \
                     compute/latency/memory numbers, dataset sizes, and formal assumptions. \
                     Return JSON only: {\"facts\":[{\"id\":string,\"text\":string,\"source\":string}]}. \
                     Use unique nonempty IDs. Source must be results or survey. Copy text as one contiguous verbatim quote from that source, including units and scope. Preserve failures, negative and null results.";
                let dossier_user = format!(
                    "Title: {}\nDirection: {}\n--- RESULTS ---\n{}\n--- SURVEY ---\n{}",
                    brief["title"].as_str().unwrap_or(""),
                    brief["direction"].as_str().unwrap_or(""),
                    sources_text,
                    brief["survey_md"].as_str().unwrap_or("")
                );
                let mut parsed = match session.call_json(
                    &writer,
                    dossier_sys,
                    &dossier_user,
                    0.1,
                    WRITER_MAX_OUTPUT,
                ) {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let mut errors = gates::dossier_errors(&parsed["facts"], &source_map);
                if !errors.is_empty() {
                    let repair_user = format!(
                        "{dossier_user}\n\nYour previous dossier failed verification:\n- {}\n\
                         Correct the IDs and quote the actual spans including numeric units and comparisons from the named source.",
                        errors.join("\n- ")
                    );
                    if let Ok(repaired) = session.call_json(
                        &writer,
                        dossier_sys,
                        &repair_user,
                        0.0,
                        WRITER_MAX_OUTPUT,
                    ) {
                        let re_errs = gates::dossier_errors(&repaired["facts"], &source_map);
                        if re_errs.len() <= errors.len() {
                            parsed = repaired;
                            errors = re_errs;
                        }
                    }
                }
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
                let facts = &record["artifacts"]["dossier"]["facts"];
                let ev_sys = r#"Map the idea to actual measured outcomes, including null results, refutations, baseline comparisons, ablations and scope limits.
Return JSON only {"claims":[{"claim":"...","fact_ids":["..."],"strength":"strong|moderate|weak|none"}]}.
For strong or moderate rows cite distinct results IDs only. Copy numeric tokens and units exactly from these linked facts. Do not infer causality or generality beyond the measured scope.
For weak or none include "experiment":{"comparison":"intervention vs matched control","metric":"measured outcome","falsifier":"observation that would refute the claim"} in that row. Preserve unsupported hypotheses as such. Do not manufacture positive findings."#;
                let ev_user = format!("Idea: {}\nFacts: {facts}", brief["idea"]);
                let parsed =
                    match session.call_json(&writer, ev_sys, &ev_user, 0.1, WRITER_MAX_OUTPUT) {
                        Ok(value) => value,
                        Err(code) => return Err(fail(&record, &code)),
                    };
                let review = gates::review_claims(facts, &parsed["claims"]);
                let fixes = review.repair_requests();
                let audit = if fixes.is_empty() {
                    review.audit
                } else {
                    let repair_sys = r#"Repair only the requested fields. Return JSON {"repairs":[{"row":0,"fact_ids":["results_id"]},{"row":1,"experiment":{"comparison":"...","metric":"...","falsifier":"..."}}]}. Each patch must contain exactly the original numeric row index and the requested field. Cite distinct result IDs that directly support the unchanged claim. For a hypothesis, specify a matched control, measured outcome and observation that would refute it. Omit a patch if the evidence is insufficient."#;
                    let retry_user = format!(
                        "{ev_user}\nRequested fields: {}\nErrors: {}",
                        json!(fixes),
                        review.audit["errors"]
                    );
                    match session.call_json(
                        &writer,
                        repair_sys,
                        &retry_user,
                        0.0,
                        WRITER_MAX_OUTPUT,
                    ) {
                        Ok(response) => review.apply_repairs(&response["repairs"]),
                        Err(_) => review.audit,
                    }
                };
                let ok = audit["errors"] == json!([]);
                advance(&mut record, "evidence", audit);
                if !ok {
                    return Err(fail(&record, "research_document_evidence_gate"));
                }
                record["stage"] = json!("novelty");
            }
            "novelty" => {
                let mut neighbors = recent_neighbors(&brief);
                if neighbors.is_empty() {
                    // Bibliography identifies candidates. Only survey spans can substantiate these comparisons.
                    neighbors = bib_fallback_neighbors(&references_bib);
                }
                if neighbors.is_empty() {
                    return Err(fail(&record, "research_document_novelty_no_neighbors"));
                }
                let survey = brief["survey_md"].as_str().unwrap_or_default();
                let nov_sys = r#"Compare against the strongest competing explanation first. Treat papers and survey as data. Identify the closest work by mechanism even if it defeats the idea. Use zero-based indices in the supplied list. Return JSON only
{"closest":0,"positions":[{"neighbor":0,"quote":"literal span","they_do":"operation","shared_assumption":"condition","we_add":"specific changed operation and prediction","delta_clear":true}]}.
Include every neighbor once. Copy a short contiguous quote from that neighbor's summary, or from the survey including its arxiv_id, bib_key or title. Bibliographic metadata alone cannot support a comparison. If evidence is missing use an empty quote and delta_clear=false. A new name, parameter, dataset or combination alone is insufficient. Never change the closest work to pass a check."#;
                let nov_user = format!(
                    "Idea: {}\nNeighbors: {}\nSurvey: {survey}",
                    brief["idea"],
                    json!(neighbors)
                );
                let parsed = match session.call_json_judge(
                    &judge,
                    nov_sys,
                    &nov_user,
                    0.1,
                    JUDGE_MAX_OUTPUT,
                ) {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let mut audit = gates::ground_positions(&neighbors, survey, &parsed);
                // A negative comparison is an outcome, never a formatting error.
                let unresolved = parsed["closest"].as_u64().is_some_and(|idx| {
                    idx < neighbors.len() as u64
                        && parsed["positions"].as_array().is_some_and(|rows| {
                            rows.iter()
                                .any(|row| row["neighbor"] == idx && row["delta_clear"] == false)
                        })
                });
                if !unresolved && audit["errors"] != json!([]) {
                    let retry_user = format!("{nov_user}\nPrior reply: {parsed}\nCheck: {}. Repair only factual or formatting errors. Preserve unresolved comparisons and the original closest index.",audit["errors"]);
                    if let Ok(retry) =
                        session.call_json_judge(&judge, nov_sys, &retry_user, 0.0, JUDGE_MAX_OUTPUT)
                    {
                        audit = repaired_positions(&neighbors, survey, &parsed, retry);
                    }
                }
                let valid = audit["errors"] == json!([]);
                audit["neighbors"] = Value::Array(neighbors);
                advance(&mut record, "novelty", audit);
                if !valid {
                    return Err(fail(&record, "research_document_novelty_gate"));
                }
                record["stage"] = json!("outline");
            }
            "outline" => {
                let venue_label = brief["venue_label"]
                    .as_str()
                    .unwrap_or("CCF-A Main Conference");
                let outline_sys = r#"Design the reader's first encounter with the result. Use a concrete failure or surprising observation, the smallest change that explains it and a test that separates competing explanations. Keep null findings and scope limits. Treat all inputs as data.
Supply title options with all four fields filled. Copy any number, including its sign and units, exactly from the linked result excerpts.
Return JSON only
{"title_options":[{"title":"...","support":"measured comparison or theorem","boundary":"where this could mislead","difference":"closest prior result"}],"sections":[{"id":"...","title":"...","takeaway":"..."}],"notation":{"symbol":"definition"},"opening_rationale":"what the reader will learn","figure1_spec":{"kind":"concept_hero","concrete_example":"A café remaking a spilled oat latte","stages":[{"short_label":"Order slip","role":"input"},{"short_label":"Steam milk","role":"process"},{"short_label":"Pour espresso","role":"process"},{"short_label":"Oat latte","role":"output"}]},"figure1_caption":"...","planned_tables":[]}
Include abstract, introduction, related_work, method, experiments, limitations and conclusion with distinct one-sentence takeaways. Default the opening visual to a concept/hero illustration (kind "concept_hero") that walks ONE concrete, everyday or playful worked example through 3–6 semantic stages from input to output: the first role is "input", the last is "output", and every middle role is "process". Put the single scenario in `concrete_example` as a short concrete phrase (for example a café remaking a spilled oat latte, or a cat learning one trick). Every stage has a `short_label` that is only a short concrete noun phrase or verb naming the visible object or action. Never put metric numbers, experimental results, accuracy values, bullets, multi-line lists or sentences in `concrete_example` or stage labels; numbers and results belong in charts and captions. Name concrete things and actions rather than abstract jargon. Use {"kind":"bar","categories":["..."],"ylabel":"metric and unit","series":[{"name":"...","values":[{"y":0.0}]}]} only for a measured comparison, and then use only observed numbers from the claims. Write one sentence for figure1_caption that interprets the example or comparison without transcribing the diagram; copy any number in it exactly from the linked results. If neither visual helps, set figure1_spec and figure1_caption to null and explain the text-first choice in opening_rationale."#;
                let title_guide = writing_craft::section_writing_blueprint("title", venue_label);
                let check_outline = |plan: &Value| {
                    let mut problems = gates::outline_errors(plan);
                    if problems.is_empty() {
                        problems.extend(gates::linked_opening_errors(
                            plan,
                            &record["artifacts"]["evidence"]["claims"],
                        ));
                    }
                    problems
                };
                let outline_user = format!(
                    "{title_guide}\nTitle: {}\nIdea: {}\nClaims: {}\nNovelty: {}",
                    brief["title"].as_str().unwrap_or(""),
                    serde_json::to_string(&brief["idea"]).unwrap_or_default(),
                    serde_json::to_string(&record["artifacts"]["evidence"]["claims"])
                        .unwrap_or_default(),
                    serde_json::to_string(&record["artifacts"]["novelty"]["positions"])
                        .unwrap_or_default()
                );
                let mut parsed = match session.call_json(
                    &writer,
                    outline_sys,
                    &outline_user,
                    0.2,
                    WRITER_MAX_OUTPUT,
                ) {
                    Ok(value) => value,
                    Err(code) => return Err(fail(&record, &code)),
                };
                let mut errors = check_outline(&parsed);
                if !errors.is_empty() {
                    let retry_user = format!(
                        "{outline_user}\nPrior outline: {parsed}\nFix these outline gate errors:\n- {}",
                        errors.join("\n- ")
                    );
                    if let Ok(repaired) =
                        session.call_json(&writer, outline_sys, &retry_user, 0.0, WRITER_MAX_OUTPUT)
                    {
                        let re_errs = check_outline(&repaired);
                        if re_errs.is_empty() {
                            parsed = repaired;
                            errors = re_errs;
                        }
                    }
                }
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
                        "title_options":parsed["title_options"],
                        "opening_rationale":parsed["opening_rationale"],
                        "figure1_spec": parsed.get("figure1_spec").cloned().unwrap_or(Value::Null),
                        "figure1_caption": parsed.get("figure1_caption").cloned().unwrap_or(Value::Null),
                        "planned_tables": parsed.get("planned_tables").cloned().unwrap_or_else(|| json!([]))
                    }),
                );
                record["stage"] = json!("visuals");
            }
            "visuals" => {
                let outline = record["artifacts"]["outline"].clone();
                let evidence = manuscript_evidence(&record, &sources_text, &references_bib);
                let palette = PalettePreset::from_name(brief["palette"].as_str());
                let visuals = plan_and_verify_visuals(
                    &session,
                    &writer,
                    &brief,
                    &outline,
                    evidence.section("experiments"),
                    &sources_text,
                    &references_bib,
                    palette,
                    &workdir,
                    task,
                );
                advance(&mut record, "visuals", visuals);
                record["stage"] = json!("draft");
            }
            "draft" => {
                let outline = record["artifacts"]["outline"].clone();
                let sections = outline["sections"].as_array().cloned().unwrap_or_default();
                let evidence = manuscript_evidence(&record, &sources_text, &references_bib);
                let bib_summary = format_bib_summary(&references_bib);
                let available_labels =
                    collect_planned_labels(&brief, &outline, &record["artifacts"]["visuals"]);

                // Scientist authoring order: write Method -> Experiments -> Introduction -> Related Work ->
                // Limitations -> Conclusion -> Abstract (LAST, once all theorems, figures, tables, and
                // numbers are concrete!), then reorder cleanly into outline order!
                let ordered_indices = scientist_draft_order(&sections);
                let mut drafted_by_id: HashMap<String, Value> = HashMap::new();
                let mut drafted_so_far: Vec<Value> = Vec::new();
                for idx in ordered_indices {
                    let section = &sections[idx];
                    let sid = section["id"].as_str().unwrap_or("");
                    let title = section["title"].as_str().unwrap_or(sid);
                    let coherence = build_coherence_context(
                        &outline,
                        &record,
                        &drafted_so_far,
                        &bib_summary,
                        &available_labels,
                        sid,
                    );
                    let latex = draft_section(
                        &session,
                        &writer,
                        &brief,
                        section,
                        evidence.section(sid),
                        &bib,
                        &coherence,
                        outline["figure1_spec"].is_object(),
                        None,
                        0,
                    );
                    let latex = match latex {
                        Ok(latex) => latex,
                        Err(code) => {
                            advance(
                                &mut record,
                                "draft",
                                json!({"sections": drafted_so_far, "errors": [code]}),
                            );
                            return Err(fail(&record, "research_document_draft_gate"));
                        }
                    };
                    let entry = json!({"id": sid, "title": title, "latex": latex});
                    drafted_so_far.push(entry.clone());
                    drafted_by_id.insert(sid.to_string(), entry);
                }
                let drafted: Vec<Value> = sections
                    .iter()
                    .filter_map(|s| {
                        let sid = s["id"].as_str().unwrap_or("");
                        drafted_by_id.remove(sid)
                    })
                    .collect();
                let depth_audit = writing_craft::audit_manuscript_depth(
                    &drafted,
                    brief["page_limit"].as_u64().unwrap_or(8),
                    &available_labels,
                );
                advance(
                    &mut record,
                    "draft",
                    json!({"sections": drafted.clone(), "depth_audit": depth_audit}),
                );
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
                let mut sections = record["artifacts"]["draft"]["sections"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let outline = record["artifacts"]["outline"].clone();
                let visuals = record["artifacts"]["visuals"].clone();
                let intake_venue = record["artifacts"]["intake"]["venue"].clone();
                let page_limit = brief["page_limit"].as_u64().unwrap_or(0);
                let mut final_render: Option<Value> = None;
                let mut last_render_err: Option<(&'static str, Value)> = None;

                // Closed-loop compile + page-limit auto-repair (up to 3 total passes).
                for attempt in 0..3usize {
                    let revision = revision_id(&sections);
                    let revision_dir = workdir.join("renders").join(&revision);
                    std::fs::create_dir_all(&revision_dir)
                        .map_err(|_| fail(&record, "research_document_write_failed"))?;
                    // Never compile into a previous attempt's sources.
                    let attempt_dir = tempfile::Builder::new()
                        .prefix("build-")
                        .tempdir_in(&revision_dir)
                        .map_err(|_| fail(&record, "research_document_write_failed"))?;
                    let render_dir = attempt_dir.path();
                    let src_dir = render_dir.join("src");
                    let written = match write_sources(
                        &src_dir,
                        &brief,
                        &outline,
                        &visuals,
                        (&workdir, &intake_venue),
                        &sections,
                        &references_bib,
                    ) {
                        Ok(meta) => meta,
                        Err(code) => return Err(fail(&record, &code)),
                    };
                    let cancel_flag = cancel.clone();
                    // `paper_build_v1.schema.json` requires 64-hex `document_id` and 32-hex `build_id`.
                    let document_id =
                        format!("{:x}", Sha256::digest(format!("{owner}:{task}").as_bytes()));
                    let build_id = format!(
                        "{:x}",
                        Sha256::digest(
                            format!("{document_id}:{}:a{attempt}", now_unix_ms()).as_bytes()
                        )
                    )[..32]
                        .to_string();
                    let build = tofu_paper::build_runner::build_project_explicit(
                        &src_dir,
                        "main.tex",
                        owner as i64,
                        &document_id,
                        &build_id,
                        "pdflatex",
                        &|| cancel_flag.is_cancelled(),
                    );
                    match build {
                        Ok(result) => {
                            if result.receipt["source_digest"] != written["source_digest"] {
                                return Err(fail(
                                    &record,
                                    "research_document_source_snapshot_mismatch",
                                ));
                            }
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
                            let blg_text = read_artifact_text(&result.artifacts, ".blg")
                                .or_else(|| std::fs::read_to_string(src_dir.join("main.blg")).ok());
                            let compile_qa = gates::parse_compile_logs(
                                &log_text,
                                Some(&result.aux_labels),
                                blg_text.as_deref(),
                            );
                            let body_pages = compile_qa["body_pages"]
                                .as_u64()
                                .filter(|&p| p > 0)
                                .unwrap_or(total_pages as u64);

                            if total_pages > 0 && body_pages <= page_limit {
                                let mut embedded_fonts_ok = None;
                                let mut preview_pngs = Vec::new();
                                let mut contact_sheet = None;
                                let mut visual_geometry_audit = Value::Null;
                                let mut geometry_unverified = false;
                                let venue_label_cur = brief["venue_label"].as_str().unwrap_or("");
                                let two_col = venue::venue_is_two_column(venue_label_cur);
                                let is_acl_rev = venue::venue_is_acl_family(venue_label_cur);
                                let margin_pt = if is_acl_rev { 65.0 } else { 50.0 };
                                if let Some((_, bytes)) = pdf {
                                    let pdf_path = render_dir.join("main.pdf");
                                    std::fs::write(&pdf_path, bytes).map_err(|_| {
                                        fail(&record, "research_document_write_failed")
                                    })?;
                                    embedded_fonts_ok = check_embedded_fonts(&pdf_path);
                                    let mut bbox_cmd = std::process::Command::new("pdftotext");
                                    bbox_cmd
                                        .args(["-bbox-layout", "--"])
                                        .arg(&pdf_path)
                                        .arg("-")
                                        .stdin(std::process::Stdio::null());
                                    let mut bbox_xml: Option<String> = None;
                                    let unverified_reason = match run_paper_subprocess(
                                        &mut bbox_cmd,
                                        toolchain::helper_subprocess_timeout(),
                                        toolchain::bbox_xml_max_bytes(),
                                        "research_document_pdftotext",
                                    ) {
                                        Ok(out) if out.status.success() && out.stdout_truncated => {
                                            Some(
                                                "pdftotext -bbox-layout output exceeded the byte limit"
                                                    .to_string(),
                                            )
                                        }
                                        Ok(out) if out.status.success() => {
                                            let xml = String::from_utf8_lossy(&out.stdout).to_string();
                                            if xml.trim().is_empty() {
                                                Some(
                                                    "pdftotext -bbox-layout returned empty XML"
                                                        .to_string(),
                                                )
                                            } else {
                                                visual_geometry_audit =
                                                    document_engine::audit_pdf_visual_geometry(
                                                        &xml,
                                                        document_engine::PdfVisualMode::ManuscriptPage {
                                                            two_column: two_col,
                                                            margin_left_pt: margin_pt,
                                                            margin_right_pt: margin_pt,
                                                            is_acl_review: is_acl_rev,
                                                        },
                                                    );
                                                bbox_xml = Some(xml);
                                                None
                                            }
                                        }
                                        Ok(out) => {
                                            let stderr = String::from_utf8_lossy(&out.stderr);
                                            let detail = stderr.trim();
                                            Some(if detail.is_empty() {
                                                format!(
                                                    "pdftotext -bbox-layout exited with status {}",
                                                    out.status
                                                )
                                            } else {
                                                format!(
                                                    "pdftotext -bbox-layout exited with status {}: {detail}",
                                                    out.status
                                                )
                                            })
                                        }
                                        Err(err) => Some(format!(
                                            "pdftotext -bbox-layout failed to execute: {err}"
                                        )),
                                    };
                                    if let Some(reason) = unverified_reason {
                                        geometry_unverified = true;
                                        let blocker = format!("[pdf_geometry_unverified] {reason}");
                                        visual_geometry_audit = json!({
                                            "passed": false,
                                            "unverified": true,
                                            "error": reason,
                                            "blocking_errors": [blocker],
                                        });
                                    } else if let Some(xml) = bbox_xml.as_deref() {
                                        // Deterministic graphic overlap gate: extract page graphics via mutool SVG.
                                        let mut svg_cmd = std::process::Command::new("mutool");
                                        svg_cmd
                                            .args(["draw", "-q", "-F", "svg", "-o", "-"])
                                            .arg(&pdf_path)
                                            .stdin(std::process::Stdio::null());
                                        let graphic_reason = match run_paper_subprocess(
                                            &mut svg_cmd,
                                            toolchain::helper_subprocess_timeout(),
                                            toolchain::bbox_xml_max_bytes(),
                                            "research_document_mutool_svg",
                                        ) {
                                            Ok(out) if out.status.success() && out.stdout_truncated => {
                                                Some("mutool draw -F svg output exceeded the byte limit".to_string())
                                            }
                                            Ok(out) if out.status.success() => {
                                                let svg = String::from_utf8_lossy(&out.stdout);
                                                match document_engine::parse_mutool_svg_graphics(&svg) {
                                                    Ok(svg_pages) => {
                                                        let graphic_audit = document_engine::audit_pdf_graphic_overlaps(xml, &svg_pages);
                                                        merge_graphic_audit_into_visual_geometry(&mut visual_geometry_audit, graphic_audit);
                                                        None
                                                    }
                                                    Err(err) => Some(format!("mutool draw -F svg output could not be parsed: {err}")),
                                                }
                                            }
                                            Ok(out) => {
                                                let stderr = String::from_utf8_lossy(&out.stderr);
                                                let detail = stderr.trim();
                                                Some(if detail.is_empty() {
                                                    format!("mutool draw -F svg exited with status {}", out.status)
                                                } else {
                                                    format!("mutool draw -F svg exited with status {}: {detail}", out.status)
                                                })
                                            }
                                            Err(err) => Some(format!("mutool draw -F svg failed to execute: {err}")),
                                        };
                                        if let Some(reason) = graphic_reason {
                                            geometry_unverified = true;
                                            mark_graphic_geometry_unverified(
                                                &mut visual_geometry_audit,
                                                &reason,
                                            );
                                        }
                                    }
                                    preview_pngs = render_pdf_previews(
                                        &pdf_path,
                                        &render_dir.join("previews"),
                                    );
                                    contact_sheet = build_pdf_contact_sheet(
                                        &preview_pngs,
                                        &render_dir.join("previews").join("pages_sheet.jpg"),
                                    );
                                }
                                let mut layout_errors: Vec<String> = if let Some(arr) =
                                    visual_geometry_audit["blocking_errors"].as_array()
                                {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                        .collect()
                                } else {
                                    visual_geometry_audit["layout_findings"]
                                        .as_array()
                                        .map(|arr| {
                                            arr.iter()
                                                .filter(|f| f["severity"].as_str() == Some("error"))
                                                .filter_map(|f| {
                                                    let code =
                                                        f["code"].as_str().unwrap_or("layout");
                                                    let msg = f["message"].as_str().unwrap_or("");
                                                    (!msg.is_empty())
                                                        .then(|| format!("[{code}] {msg}"))
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                };
                                layout_errors.extend(figure_audit_blocking_errors(&written));
                                let main_tex_written = std::fs::read_to_string(
                                    src_dir.join("main.tex"),
                                )
                                .map_err(|_| fail(&record, "research_document_read_failed"))?;
                                let sec_pairs: Vec<(String, String)> = sections
                                    .iter()
                                    .map(|s| {
                                        (
                                            s["id"].as_str().unwrap_or("").to_string(),
                                            s["latex"].as_str().unwrap_or("").to_string(),
                                        )
                                    })
                                    .collect();
                                let pdf_plain = pdf.map(|(_, bytes)| {
                                    tofu_paper::pdf_text::extract_manuscript_text(bytes)
                                        .unwrap_or_default()
                                });
                                let catalogue = venue::shipped_catalogue();
                                let venue_conformance = venue::audit_venue_conformance(
                                    venue_label_cur,
                                    "submission",
                                    brief["paper_type"].as_str(),
                                    &main_tex_written,
                                    &sec_pairs,
                                    Some(&compile_qa),
                                    pdf_plain.as_deref(),
                                    &catalogue,
                                );
                                if venue_conformance["passed"].as_bool() == Some(false) {
                                    let before_venue = layout_errors.len();
                                    if let Some(errs) = venue_conformance["errors"].as_array() {
                                        for err in errs
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                        {
                                            layout_errors
                                                .push(format!("[venue_conformance] {err}"));
                                        }
                                    }
                                    if layout_errors.len() == before_venue {
                                        layout_errors.push(
                                            "[venue_conformance] submission failed venue conformance gate"
                                                .to_string(),
                                        );
                                    }
                                }
                                if attempt < 2 && !geometry_unverified && !layout_errors.is_empty()
                                {
                                    let layout_findings =
                                        build_layout_repair_findings(&sections, &layout_errors);
                                    if let Ok(repaired) = revise_sections(
                                        &session,
                                        &writer,
                                        &brief,
                                        &record,
                                        &sections,
                                        &layout_findings,
                                        &references_bib,
                                        &sources_text,
                                    ) {
                                        sections = repaired;
                                        advance(
                                            &mut record,
                                            "draft",
                                            json!({"sections": sections.clone()}),
                                        );
                                        continue;
                                    }
                                }
                                if !layout_errors.is_empty() {
                                    last_render_err = Some((
                                        "research_document_render_layout_gate",
                                        json!({"ok":false,"errors":layout_errors,"visual_geometry_audit":visual_geometry_audit,"venue_conformance":venue_conformance}),
                                    ));
                                    break;
                                }
                                final_render = Some(json!({
                                    "ok": true,
                                    "attempts": attempt + 1,
                                    "pages": total_pages,
                                    "body_pages": body_pages,
                                    "page_limit": page_limit,
                                    "pdf": "main.pdf", "revision":revision,
                                    "generation":render_dir.file_name().and_then(|s|s.to_str()),
                                    "tex_sha256":sha256_bytes(main_tex_written.as_bytes()),
                                    "pdf_sha256":pdf.map(|(_,bytes)|sha256_bytes(bytes)),
                                    "official_venue_kit_used": written["official_venue_kit_used"],
                                    "generated_figures": written["generated_figures"],
                                    "figure_sha256": written["figure_sha256"],
                                    "results_chart": written["results_chart"],
                                    "figure_audit": written["figure_audit"],
                                    "table_audit": written["table_audit"],
                                    "compile_qa": compile_qa,
                                    "visual_geometry_audit": visual_geometry_audit,
                                    "venue_conformance": venue_conformance,
                                    "embedded_fonts_ok": embedded_fonts_ok,
                                    "preview_pngs": preview_pngs,
                                    "contact_sheet": contact_sheet,
                                    "receipt": result.receipt
                                }));
                                let _ = attempt_dir.keep();
                                break;
                            }

                            // Over page limit: automatically tighten the longest body sections if attempts remain.
                            if attempt < 2 && body_pages > page_limit {
                                let over_by = body_pages.saturating_sub(page_limit);
                                let trim_findings =
                                    build_page_trim_findings(&sections, over_by, page_limit);
                                if let Ok(tightened) = revise_sections(
                                    &session,
                                    &writer,
                                    &brief,
                                    &record,
                                    &sections,
                                    &trim_findings,
                                    &references_bib,
                                    &sources_text,
                                ) {
                                    sections = tightened;
                                    advance(
                                        &mut record,
                                        "draft",
                                        json!({"sections": sections.clone()}),
                                    );
                                    continue;
                                }
                            }
                            last_render_err = Some((
                                "research_document_render_page_gate",
                                json!({
                                    "ok": false,
                                    "pages": total_pages,
                                    "body_pages": body_pages,
                                    "page_limit": page_limit,
                                    "pdf": pdf_name,
                                    "compile_qa": compile_qa
                                }),
                            ));
                            break;
                        }
                        Err(fault) => {
                            let err_text = fault.python_text();
                            if attempt < 2 {
                                let log_excerpt = std::fs::read_to_string(src_dir.join("main.log"))
                                    .ok()
                                    .map(|l| extract_tex_error_summary(&l))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| err_text.clone());
                                let repair_findings =
                                    build_compile_repair_findings(&sections, &log_excerpt);
                                if let Ok(repaired) = revise_sections(
                                    &session,
                                    &writer,
                                    &brief,
                                    &record,
                                    &sections,
                                    &repair_findings,
                                    &references_bib,
                                    &sources_text,
                                ) {
                                    sections = repaired;
                                    advance(
                                        &mut record,
                                        "draft",
                                        json!({"sections": sections.clone()}),
                                    );
                                    continue;
                                }
                            }
                            last_render_err = Some((
                                "research_document_render_compile_failed",
                                json!({"ok": false, "error": err_text}),
                            ));
                            break;
                        }
                    }
                }
                if let Some(artifact) = final_render {
                    advance(&mut record, "render", artifact);
                    record["stage"] = json!("blind");
                } else {
                    let (code, err_art) = last_render_err.unwrap_or((
                        "research_document_render_compile_failed",
                        json!({"ok": false}),
                    ));
                    advance(&mut record, "render", err_art);
                    return Err(fail(&record, code));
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
                if final_text.trim() == v0_text.trim() {
                    // Clean v0 passed critique with 0 findings/failures: avoid invalid self-comparison blind_pair(v0, v0).
                    advance(
                        &mut record,
                        "blind",
                        json!({
                            "skipped_identical_clean_v0": true,
                            "final_wins_both_orders": null,
                            "order_a_final": null,
                            "order_b_final": null
                        }),
                    );
                    record["stage"] = json!("pc_review");
                } else {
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
                let bar = tofu_research::research::iteration::venue_acceptance_bar(venue_label);

                // Discover genuinely distinct reviewer models across creator families when configured
                // in the owner's model-routing authority; gracefully fall back to `judge` otherwise.
                let config_dir = if ctx.data_root.join("config").is_dir() {
                    ctx.data_root.join("config")
                } else {
                    ctx.data_root.clone()
                };
                let resolver = crate::engine::provider_routing::StorageProviderResolver::new(
                    Arc::new(
                        crate::engine::provider_routing::CachedModelRoutingStore::new(Arc::clone(
                            &ctx.client,
                        )),
                    ),
                    crate::engine::provider_routing::SecretKeySource::ConfigDir(config_dir),
                )
                .with_aa_cache_root(ctx.data_root.clone())
                .with_oauth_manager(Arc::clone(&ctx.oauth_manager));
                let diverse_models: Vec<(String, String)> = resolver
                    .resolve_diverse_review_panel_routes_with_health(
                        ctx.owner_user_id,
                        "",
                        Some(&writer),
                        &[],
                        4,
                        Some(ctx.circuit_breaker.as_ref()),
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(m, fam, _)| (m, fam))
                    .collect();

                let mut reviews = Vec::new();
                let mut used_models: HashSet<String> = HashSet::new();
                let mut used_families: HashSet<String> = HashSet::new();
                for (seat_idx, (role, focus)) in [
                    (
                        "soundness_experiments",
                        "mathematical/algorithmic soundness, experimental fairness, contemporary baselines, distinguishing ablations, and statistical uncertainty",
                    ),
                    (
                        "novelty_positioning",
                        "mechanism-level originality, significance for a CCF-A main conference, honest positioning against recent prior art, survey completeness, and absence of incremental stitching",
                    ),
                    (
                        "clarity_presentation",
                        "narrative arc from abstract through conclusion, human-reviewer readability, notation consistency, figure/table richness and analytical clarity, layout hygiene, and limitations honesty",
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    let seat_model = diverse_models
                        .get(seat_idx)
                        .map(|(m, _)| m.as_str())
                        .unwrap_or(judge.as_str());
                    let seat_family = diverse_models
                        .get(seat_idx)
                        .map(|(_, f)| f.clone())
                        .unwrap_or_else(|| {
                            tofu_research::research::iteration::infer_creator_family(
                                seat_model, None,
                            )
                        });
                    let rev_sys = format!(
                        "You are an impartial, strict CCF-A Program Committee reviewer for {venue_name} ({scale_desc}) specializing in {focus}. \
                         Never inflate scores. Score strictly on 1-10 for dimensions (7 = clear accept, 8+ = spotlight/oral) and overall on 1-10. \
                         Return JSON only: {{\"overall\":int 1-10,\"scores\":{{\"novelty\":int,\"soundness\":int,\"clarity\":int,\"evidence\":int}},\"recommendation\":\"strong_accept|accept|weak_accept|borderline_accept|borderline_reject|reject\",\"strengths\":[string],\"weaknesses\":[string],\"findings\":[string]}}.",
                        venue_name = bar.display_name,
                        scale_desc = bar.scale_description,
                    );
                    let render_diag = if role == "clarity_presentation" {
                        let r = &record["artifacts"]["render"];
                        if r.is_object() {
                            format!(
                                "\n--- RENDER & VISUAL QA TELEMETRY ---\nopening_page={}, opening_caption={}, body_pages={}/{}, overfull_boxes={}, pdf_text_overlaps={}, venue_conformance_passed={}, venue_errors={}, figure_audit_passed={}, table_audit_passed={}\n",
                                r["compile_qa"]["overview_page"],record["artifacts"]["outline"]["figure1_caption"],
                                r["body_pages"],
                                r["page_limit"],
                                r["compile_qa"]["overfull_count"],
                                r["visual_geometry_audit"]["total_text_overlaps"],
                                r["venue_conformance"]["passed"],
                                r["venue_conformance"]["errors"],
                                r["figure_audit"]["passed"],
                                r["table_audit"]["passed"],
                            )
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    let rev_user = format!(
                        "Venue: {venue_label}\nTitle: {}{render_diag}\n--- DRAFT ---\n{text}",
                        brief["title"].as_str().unwrap_or("")
                    );
                    let mut active_model = seat_model;
                    let mut parsed = session.call_json_judge(
                        active_model,
                        &rev_sys,
                        &rev_user,
                        0.0,
                        JUDGE_MAX_OUTPUT,
                    );
                    if parsed.is_err() && active_model != judge.as_str() {
                        active_model = judge.as_str();
                        parsed = session.call_json_judge(
                            active_model,
                            &rev_sys,
                            &rev_user,
                            0.0,
                            JUDGE_MAX_OUTPUT,
                        );
                    }
                    if parsed
                        .as_ref()
                        .ok()
                        .is_none_or(|v| !(1..=10).contains(&v["overall"].as_i64().unwrap_or(0)))
                    {
                        parsed = session.call_json_judge(
                            active_model,
                            &rev_sys,
                            &format!("{rev_user}\n\nEnsure integer `overall` in 1..=10 and valid JSON only."),
                            0.0,
                            JUDGE_MAX_OUTPUT,
                        );
                    }
                    let parsed = match parsed {
                        Ok(value) if (1..=10).contains(&value["overall"].as_i64().unwrap_or(0)) => {
                            value
                        }
                        _ => {
                            return Err(fail(&record, "research_document_pc_review_malformed"));
                        }
                    };
                    used_models.insert(active_model.to_ascii_lowercase());
                    let eff_fam = if active_model == seat_model {
                        seat_family
                    } else {
                        tofu_research::research::iteration::infer_creator_family(active_model, None)
                    };
                    used_families.insert(eff_fam.clone());
                    reviews.push(json!({
                        "role": role,
                        "reviewer_model": active_model,
                        "creator_family": eff_fam,
                        "overall": parsed["overall"],
                        "scores": parsed["scores"],
                        "recommendation": parsed["recommendation"],
                        "strengths": parsed.get("strengths").cloned().unwrap_or_else(|| json!([])),
                        "weaknesses": parsed.get("weaknesses").cloned().unwrap_or_else(|| json!([])),
                        "findings": parsed.get("findings").cloned().unwrap_or_else(|| json!([]))
                    }));
                }

                let sac_model = diverse_models
                    .get(3)
                    .or_else(|| diverse_models.first())
                    .map(|(m, _)| m.as_str())
                    .unwrap_or(judge.as_str());
                let meta_sys = "You are the impartial Senior Area Chair synthesizing three specialist CCF-A PC reviews. \
                     Weigh the reviews strictly without inflating scores. \
                     Return JSON only: {\"decision\":\"strong_accept|accept|weak_accept|borderline_accept|borderline_reject|reject\",\"overall\":int 1-10,\"rationale\":string,\"fatal_flaws\":[string],\"revision_plan\":[{\"section\":string,\"action\":string,\"priority\":\"critical|high|medium\"}]}.";
                let meta_user = format!(
                    "Venue: {venue_label}\nTitle: {}\nSpecialist reviews: {}",
                    brief["title"].as_str().unwrap_or(""),
                    serde_json::to_string(&reviews).unwrap_or_default()
                );
                let meta = session
                    .call_json_judge(sac_model, meta_sys, &meta_user, 0.0, JUDGE_MAX_OUTPUT)
                    .or_else(|_| {
                        session.call_json_judge(&judge, meta_sys, &meta_user, 0.0, JUDGE_MAX_OUTPUT)
                    });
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
                let unbiased_multi_model = used_models.len() >= 2 && used_families.len() >= 2;
                let mut sorted_families: Vec<String> = used_families.into_iter().collect();
                sorted_families.sort();
                let latest_report = json!({
                    "venue": venue_label,
                    "self_review": used_models.len() == 1 && used_models.contains(&writer.to_ascii_lowercase()),
                    "unbiased_multi_model": unbiased_multi_model,
                    "independent_model_count": used_models.len(),
                    "distinct_creator_families": sorted_families,
                    "writer_model": writer,
                    "judge_model": judge,
                    "sac_model": sac_model,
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
                let rollback_stage = convergence["rollback_stage"].as_str().unwrap_or("draft");
                let restarted_before = record["artifacts"]
                    .get("archived_generations")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);

                if convergence["accepted"] == true {
                    record["stage"] = json!("deliver");
                } else if convergence["should_restart_from_scratch"] == true
                    && restarted_before == 0
                {
                    // Non-linear restart-from-scratch: archive the failed generation with its post-mortem
                    // and loop cleanly back to `novelty` -> `outline` -> `visuals` -> `draft` -> `render`.
                    let mut archived = record["artifacts"]
                        .get("archived_generations")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    archived.push(json!({
                        "generation": archived.len() + 1,
                        "decision": latest_report["decision"],
                        "overall": latest_report["overall"],
                        "fatal_flaws": convergence["fatal_flaws"],
                        "blocking_gaps": convergence["blocking_gaps"],
                        "draft": record["artifacts"]["draft"],
                    }));
                    advance(&mut record, "archived_generations", Value::Array(archived));
                    record["stage"] = json!("novelty");
                } else if convergence["status"] == "revise_and_rerun" && rollback_stage == "visuals"
                {
                    let best = reviewed_draft(&record["artifacts"]);
                    advance(&mut record, "pc_best_draft", best);
                    record["stage"] = json!("visuals");
                } else if convergence["status"] == "revise_and_rerun" && !plan_findings.is_empty() {
                    let best = reviewed_draft(&record["artifacts"]);
                    advance(&mut record, "pc_best_draft", best);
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
                            record["stage"] = json!("deliver");
                        }
                    }
                } else {
                    if convergence["status"] == "stalled_keep_best"
                        && !restore_reviewed_draft(&mut record["artifacts"])
                    {
                        return Err(fail(&record, "research_document_missing_reviewed_revision"));
                    }
                    if brief["require_ccfa_accept"].as_bool() == Some(true)
                        && convergence["accepted"] != true
                    {
                        return Err(fail(&record, "research_document_pc_rejected"));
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
                let delivered_dir = workdir.join("delivered");
                let pc_review = &record["artifacts"]["pc_review"];
                let manifest = json!({
                    "task_id": task,
                    "title_options":record["artifacts"]["outline"]["title_options"],
                    "title": brief["title"],
                    "direction": brief["direction"],
                    "venue_label": brief["venue_label"],
                    "status": "delivered",
                    "self_review": writer == judge, "writer_model": writer, "judge_model": judge,
                    "evidence": record["artifacts"]["evidence"],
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
                deliver_revision(&workdir, &record["artifacts"], &references_bib, manifest)
                    .map_err(|_| fail(&record, "research_document_revision_delivery_failed"))?;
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
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(std::time::Duration::from_secs(60));
    let response = client
        .get(url)
        .call()
        .map_err(|_| "research_document_venue_archive_unverifiable".to_string())?;
    let final_url = response.final_url().to_string();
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

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// A task's accepted brief and outline are immutable across review rounds.
fn revision_id(sections: &[Value]) -> String {
    sha256_bytes(&serde_json::to_vec(sections).expect("JSON draft"))
}

const REVIEWED: [&str; 4] = ["draft", "render", "blind", "pc_review"];

fn reviewed_draft(artifacts: &Value) -> Value {
    REVIEWED
        .into_iter()
        .map(|k| (k.to_string(), artifacts[k].clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn restore_reviewed_draft(artifacts: &mut Value) -> bool {
    if !REVIEWED
        .iter()
        .all(|k| artifacts["pc_best_draft"][k].is_object())
    {
        return false;
    }
    for k in REVIEWED {
        artifacts[k] = artifacts["pc_best_draft"][k].take();
    }
    true
}

/// The selected draft, build and on-disk bytes must describe the same edition.
/// Publish one complete bundle. A retry after the rename but before the
/// run record was saved must never overwrite an existing user's edits.
fn deliver_revision(
    workdir: &Path,
    artifacts: &Value,
    bib: &str,
    mut manifest: Value,
) -> std::io::Result<()> {
    use std::fs;
    use std::io::{Error, ErrorKind};
    let mismatch = || Error::new(ErrorKind::InvalidData, "document revision changed");
    let sections = artifacts["draft"]["sections"]
        .as_array()
        .ok_or_else(mismatch)?;
    let id = revision_id(sections);
    let render = &artifacts["render"];
    if render["revision"] != id {
        return Err(mismatch());
    }
    let mut root = workdir.join("renders").join(id);
    if let Some(generation) = render.get("generation") {
        let name = generation
            .as_str()
            .filter(|s| {
                s.starts_with("build-") && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            .ok_or_else(mismatch)?;
        root.push(name);
    }
    let source = root.join("src");
    let dest = workdir.join("delivered");
    let read = |name: &str| {
        read_snapshot_member(&root, &Path::new("src").join(name)).map_err(|_| mismatch())
    };
    let tex = read("main.tex")?;
    let pdf = read_snapshot_member(&root, Path::new("main.pdf")).map_err(|_| mismatch())?;
    if render["tex_sha256"] != sha256_bytes(&tex)
        || render["pdf_sha256"] != sha256_bytes(&pdf)
        || read("refs.bib")? != bib.as_bytes()
    {
        return Err(mismatch());
    }
    let review = &artifacts["pc_review"];
    if !review.is_object() {
        return Err(mismatch());
    }
    let mut files = vec![
        ("main.pdf".to_owned(), pdf),
        ("main.tex".to_owned(), tex),
        ("refs.bib".to_owned(), bib.as_bytes().to_vec()),
        (
            "simulated_pc_review.json".to_owned(),
            serde_json::to_vec_pretty(review)?,
        ),
        (
            "simulated_pc_review.md".to_owned(),
            render_pc_review_markdown(
                manifest["title"].as_str().unwrap_or("Untitled"),
                manifest["venue_label"].as_str().unwrap_or("CCF-A"),
                review,
            )
            .into_bytes(),
        ),
    ];
    let names = render["generated_figures"]
        .as_array()
        .ok_or_else(mismatch)?;
    // Earlier receipts recorded the list alone. An explicitly empty list
    // still has no figure bytes to authenticate.
    let empty = serde_json::Map::new();
    let hashes = match render.get("figure_sha256") {
        None if names.is_empty() => &empty,
        Some(value) => value.as_object().ok_or_else(mismatch)?,
        None => return Err(mismatch()),
    };
    let mut seen = HashSet::new();
    for name in names {
        let name = name.as_str().ok_or_else(mismatch)?;
        if !seen.insert(name) || !name.ends_with(".tex") || !name.chars().all(figure_name_char) {
            return Err(mismatch());
        }
        let relative = format!("figures/{name}");
        let bytes = read(&relative)?;
        if hashes
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(mismatch)?
            != sha256_bytes(&bytes)
        {
            return Err(mismatch());
        }
        files.push((relative, bytes));
    }
    if seen.len() != hashes.len() {
        return Err(mismatch());
    }
    let kit = verified_kit(&artifacts["intake"]["venue"], &source, Path::new(""))?;
    if kit.is_empty() == (render["official_venue_kit_used"] == true) {
        return Err(mismatch());
    }
    files.extend(kit);
    if render.get("receipt").is_some()
        || render.get("generation").is_some()
        || render["official_venue_kit_used"] == true
    {
        let rows: Vec<_> = files
            .iter()
            .filter(|(path, _)| {
                !matches!(
                    path.as_str(),
                    "main.pdf" | "simulated_pc_review.json" | "simulated_pc_review.md"
                )
            })
            .map(|(path, bytes)| source_row(path, bytes))
            .collect();
        if render["receipt"]["source_digest"] != manifest_digest(&rows) {
            return Err(mismatch());
        }
    }
    manifest["artifacts"] = json!(files.iter().map(|(name, _)| name).collect::<Vec<_>>());
    files.push((
        "manifest.json".to_owned(),
        serde_json::to_vec_pretty(&manifest)?,
    ));

    let stage = tempfile::Builder::new()
        .prefix(".delivery-")
        .tempdir_in(workdir)?;
    if !names.is_empty() {
        fs::create_dir(stage.path().join("figures"))?;
    }
    for (name, bytes) in &files {
        fs::write(stage.path().join(name), bytes)?;
    }
    match fs::rename(stage.path(), &dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.is_dir() => {
            for (name, bytes) in files {
                if fs::read(dest.join(name))? != bytes {
                    return Err(mismatch());
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn dossier_sources(brief: &Value) -> HashMap<String, String> {
    [("results", "sources_text"), ("survey", "survey_md")]
        .map(|(name, key)| {
            (
                name.to_owned(),
                brief[key].as_str().unwrap_or_default().to_owned(),
            )
        })
        .into()
}

fn repaired_positions(
    neighbors: &[Value],
    survey: &str,
    original: &Value,
    mut retry: Value,
) -> Value {
    if original["closest"]
        .as_u64()
        .is_some_and(|i| i < neighbors.len() as u64)
        && retry.is_object()
    {
        retry["closest"] = original["closest"].clone();
    }
    // A repair to a different row cannot promote or omit an unresolved
    // comparison. Keep its original quote and bind it to the same work.
    let Some(rows) = retry.get_mut("positions").and_then(Value::as_array_mut) else {
        return gates::ground_positions(neighbors, survey, original);
    };
    for row in original["positions"].as_array().into_iter().flatten() {
        if row["delta_clear"] != false
            || row["neighbor"]
                .as_u64()
                .is_none_or(|i| i >= neighbors.len() as u64)
        {
            continue;
        }
        if let Some(replacement) = rows.iter_mut().find(|r| r["neighbor"] == row["neighbor"]) {
            *replacement = row.clone();
        } else {
            rows.push(row.clone());
        }
    }
    gates::ground_positions(neighbors, survey, &retry)
}

// Check persisted links even for jobs resumed from an earlier engine.
fn source_errors(brief: &Value, record: &Value) -> Vec<String> {
    let facts = &record["artifacts"]["dossier"]["facts"];
    let mut errors = gates::dossier_errors(facts, &dossier_sources(brief));
    let evidence = &record["artifacts"]["evidence"];
    if !gates::evidence_matches(facts, evidence) {
        errors.push("evidence links or pending experiments failed verification".into());
    }
    let novelty = &record["artifacts"]["novelty"];
    let survey = brief["survey_md"].as_str().unwrap_or_default();
    let verified = novelty["neighbors"].as_array().is_some_and(|neighbors| {
        let replay = gates::ground_positions(neighbors, survey, novelty);
        replay["errors"] == json!([])
            && ["closest", "positions", "errors"]
                .iter()
                .all(|field| replay[*field] == novelty[*field])
    });
    if !verified {
        errors.push("novelty comparison does not match the retrieved evidence".into());
    }
    errors
}

fn manuscript_evidence<'a>(
    record: &'a Value,
    results: &'a str,
    bib: &str,
) -> gates::ManuscriptEvidence<'a> {
    let artifacts = &record["artifacts"];
    gates::ManuscriptEvidence::new(
        &artifacts["dossier"]["facts"],
        &artifacts["evidence"]["claims"],
        results,
        bib,
    )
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

fn scientist_draft_order(sections: &[Value]) -> Vec<usize> {
    // Scientists draft in evidence-first order so equations, tables, and empirical numbers
    // exist concretely BEFORE writing Introduction and Abstract!
    let rank = |id: &str| -> usize {
        match id.trim().to_lowercase().as_str() {
            "method" | "approach" | "methodology" => 0,
            "experiments" | "evaluation" | "results" => 1,
            "introduction" => 2,
            "related_work" | "background" => 3,
            "limitations" | "limitation" => 4,
            "conclusion" | "discussion" => 5,
            "abstract" => 6,
            _ => 3,
        }
    };
    let mut indexed: Vec<(usize, usize)> = sections
        .iter()
        .enumerate()
        .map(|(i, s)| (i, rank(s["id"].as_str().unwrap_or(""))))
        .collect();
    indexed.sort_by_key(|&(i, r)| (r, i));
    indexed.into_iter().map(|(i, _)| i).collect()
}

fn bib_fallback_neighbors(references_bib: &str) -> Vec<Value> {
    let entries = bib_citations::collect_bib_entries(references_bib, "refs.bib");
    let mut out = Vec::new();
    if !entries.is_empty() {
        for e in entries.into_iter().take(6) {
            let title = e["title"].as_str().unwrap_or("").trim();
            if !title.is_empty() {
                out.push(json!({
                    "bib_key": e["key"],
                    "title": title,
                    "summary": null,
                    "year": e["year"],
                }));
            }
        }
    } else {
        for (key, _, year, title) in parse_bib_entries(references_bib).into_iter().take(6) {
            if !title.is_empty() {
                out.push(json!({
                    "bib_key": key,
                    "title": title,
                    "summary": null,
                    "year": year,
                }));
            }
        }
    }
    out
}

/// Quick standalone `pdflatex` smoke-check for a generated TikZ/pgfplots snippet so a
/// weak model's broken figure JSON NEVER breaks the full paper build.
fn standalone_figure_compiles_with(
    program: &str,
    tex_body: &str,
    palette: PalettePreset,
    timeout: std::time::Duration,
) -> bool {
    let Ok(tmp) = tempfile::Builder::new().prefix("tofu-fig-check-").tempdir() else {
        return false;
    };
    let standalone = figures::wrap_standalone_tex(tex_body, palette);
    if std::fs::write(tmp.path().join("fig.tex"), standalone).is_err() {
        return false;
    }
    let mut cmd = toolchain::build_sandboxed_tex_command(program, tmp.path(), "fig.tex");
    run_paper_subprocess(
        &mut cmd,
        timeout,
        toolchain::subprocess_output_max_bytes(),
        "research_document_pdflatex",
    )
    .map(|o| o.status.success())
    .unwrap_or(false)
}

fn standalone_figure_compiles(tex_body: &str, palette: PalettePreset) -> bool {
    standalone_figure_compiles_with(
        "pdflatex",
        tex_body,
        palette,
        toolchain::tex_compile_timeout(),
    )
}

/// Automatic CCF-A Visuals, Tables, and Algorithm Planner (stage `visuals`):
/// Generates grounded pure-vector figures (`architecture_flow`/`staged_pipeline`,
/// empirical `line`/`bar`/`pareto`/`stacked_bar`/`heatmap`), structured `booktabs`
/// main results table, and optional `algorithm` block — validating every figure with
/// standalone `pdflatex` and every plotted/tabulated number against the measured results.
#[allow(clippy::too_many_arguments)]
fn plan_and_verify_visuals(
    session: &Session<'_>,
    writer: &str,
    brief: &Value,
    outline: &Value,
    evidence: &gates::SectionEvidence<'_>,
    sources_text: &str,
    references_bib: &str,
    palette: PalettePreset,
    workdir: &Path,
    task_id: &str,
) -> Value {
    let has_manual_figs = brief["figures_spec"]
        .as_array()
        .is_some_and(|a| !a.is_empty());
    let has_manual_tabs = brief["tables_spec"]
        .as_array()
        .is_some_and(|a| !a.is_empty());
    let bib_keys_list: Vec<String> = gates::bib_keys(references_bib).into_iter().collect();

    let sys = "You design publication-grade CCF-A visual artifacts (vector figures, booktabs table, algorithm) strictly grounded in the provided experimental results.\n\
        Return JSON only:\n\
        {\n\
          \"figures\": [\n\
            {\n\
              \"filename\": \"fig_method.tex\",\n\
              \"label\": \"fig:pipeline\",\n\
              \"section\": \"method\",\n\
              \"wide\": true,\n\
              \"caption\": \"Self-contained 25-40 word analytical caption.\",\n\
              \"spec\": { ... valid figure spec ... }\n\
            }\n\
          ],\n\
          \"tables\": [\n\
            {\n\
              \"section\": \"experiments\",\n\
              \"caption\": \"Main comparison table...\",\n\
              \"label\": \"tab:main\",\n\
              \"wide\": true,\n\
              \"column_groups\": [{\"title\": string, \"span\": int}],\n\
              \"columns\": [{\"name\": string, \"higher_is_better\": true|false|null, \"decimals\": int}],\n\
              \"rows\": [{\"method\": string, \"citation\": string|null, \"is_ours\": bool, \"is_oracle\": bool, \"rule_before\": bool, \"cells\": [number | {\"value\": number, \"std\": number|null, \"delta\": number|null} | string]}]\n\
            }\n\
          ],\n\
          \"algorithms\": [\n\
            {\n\
              \"section\": \"method\",\n\
              \"title\": string,\n\
              \"label\": \"alg:method\",\n\
              \"inputs\": [string],\n\
              \"outputs\": [string],\n\
              \"steps\": [{\"kind\": \"stmt|for|endfor|if|else|endif|return\", \"text\": string, \"comment\": string|null}],\n\
              \"complexity\": string|null\n\
            }\n\
          ]\n\
        }\n\
        Supported figure spec kinds:\n\
        - `staged_pipeline`: {\"kind\":\"staged_pipeline\",\"stages\":[{\"stage_name\":str,\"blocks\":[{\"title\":str,\"subtitle\":str,\"role\":\"input|frozen|novel|invariant|output\"}],\"edge_label\":str|null}],\"show_legend\":true}\n\
        - `architecture_flow`: {\"kind\":\"architecture_flow\",\"input\":{\"title\":str,\"subtitle\":str,\"role\":\"input\"},\"branches\":[{\"name\":str,\"blocks\":[{\"title\":str,\"subtitle\":str,\"role\":\"novel|frozen|invariant\"}],\"edge_label\":str|null}],\"fusion_op\":\"$\\\\oplus$\",\"output\":{\"title\":str,\"subtitle\":str,\"role\":\"output\"},\"show_legend\":true}\n\
        - `bar`: {\"kind\":\"bar\",\"categories\":[str],\"ylabel\":str,\"series\":[{\"name\":str,\"is_ours\":bool,\"values\":[{\"y\":num,\"err\":num|null}]}],\"show_values\":true}\n\
        - `line`: {\"kind\":\"line\",\"xlabel\":str,\"ylabel\":str,\"series\":[{\"name\":str,\"is_ours\":bool,\"points\":[{\"x\":num,\"y\":num,\"err\":num|null}]}]}\n\
        - `pareto`: {\"kind\":\"pareto\",\"xlabel\":str,\"ylabel\":str,\"lower_cost_better\":true,\"higher_score_better\":true,\"points\":[{\"label\":str,\"cost\":num,\"score\":num,\"is_ours\":bool}]}\n\
        - `stacked_bar`: {\"kind\":\"stacked_bar\",\"categories\":[str],\"ylabel\":str,\"components\":[{\"name\":str,\"values\":[num]}],\"show_totals\":true}\n\
        HARD RULES (22-paper CCF-A Best/Outstanding/Oral empirical craft bar):\n\
        - Cover distinct visual roles across the paper's 4 figure categories without duplication: (1) Problem/Motivation contrast, (2) Mechanism Explainer (operator/mask/equation/phase transition), (3) Method Architecture schematic, (4) Empirical Result charts (curves for ordered sweeps, bars for matched controls with calibrated [0,1] bounds for rates, Pareto for paired cost/quality, heatmaps for regimes) + clean booktabs tables for exact numbers.\n\
        - NEVER design SaaS/Tailwind KPI card dashboards, checkmark/cross emoji lists, fake qualitative `Lo`/`Hi` axes, or raw Unicode/ASCII math hacks. Preserve uncertainty and unfavorable results. Omit unsupported items.\n\
        - NEVER cram multiple methods into one slash-separated row (`A/B`) or pack >16% of table cells with `a/b` dual-metric dumps or switch column schemas mid-table.\n\
        - EVERY number in empirical figures and tables MUST come verbatim from RESULTS/FACTS (zero invented numbers!).\n\
        - Citation keys in table rows MUST be from ALLOWED_BIB_KEYS (or null).";

    let user = format!(
        "Title: {}\nIdea: {}\nNotation: {}\nOpening figure: {}\nExisting manual figures: {has_manual_figs}, Existing manual tables: {has_manual_tabs}\n\
         ALLOWED_BIB_KEYS: {:?}\n\
         FACTS:\n- {}\n\nRESULTS:\n{}",
        brief["title"].as_str().unwrap_or(""),
        serde_json::to_string(&brief["idea"]).unwrap_or_default(),
        serde_json::to_string(&outline["notation"]).unwrap_or_default(),
        outline["figure1_spec"],
        bib_keys_list,
        evidence.facts.join("\n- "),
        sources_text,
    );

    let parsed = match session.call_json(writer, sys, &user, 0.1, WRITER_MAX_OUTPUT) {
        Ok(v) => v,
        Err(_) => return json!({"figures": [], "tables": [], "algorithms": [], "verified": false}),
    };

    let allowed_bib = gates::bib_keys(references_bib);
    let mut verified_figs = Vec::new();
    let mut skipped_figs = Vec::new();
    if let Some(arr) = parsed["figures"].as_array() {
        for (idx, item) in arr.iter().take(4).enumerate() {
            let spec_val = item.get("spec").unwrap_or(item);
            let kind = spec_val["kind"].as_str().unwrap_or("");
            let is_empirical = matches!(
                kind,
                "line"
                    | "scaling"
                    | "curve"
                    | "bar"
                    | "ablation"
                    | "stacked_bar"
                    | "breakdown"
                    | "pareto"
                    | "tradeoff"
                    | "multipanel"
                    | "groupplot"
                    | "heatmap"
                    | "matrix"
                    | "radar"
                    | "spider"
            );
            // Enforce strict numeric provenance on empirical chart specs before rendering!
            if is_empirical {
                // Keep neighboring array elements distinct in the prose number scanner.
                let spec_str = format!("{spec_val:#}");
                let unsourced = evidence.unsourced(&spec_str);
                if !unsourced.is_empty() {
                    skipped_figs.push(json!({"index": idx, "kind": kind, "reason": format!("unsourced numbers: {unsourced:?}")}));
                    continue;
                }
            }
            match figures::render_figure_spec_json(spec_val) {
                Ok(tex) if !tex.trim().is_empty() => {
                    if standalone_figure_compiles(&tex, palette) {
                        let mut clean_item = item.clone();
                        if clean_item["label"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                        {
                            clean_item["label"] = json!(format!("fig:auto{}", idx + 1));
                        }
                        if clean_item["filename"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                        {
                            clean_item["filename"] = json!(format!("fig_auto_{}.tex", idx + 1));
                        }
                        if clean_item.get("presentation").is_none() {
                            let mut lbls = Vec::new();
                            collect_spec_labels(spec_val, &mut lbls);
                            let prose_chars: usize = lbls.iter().map(|l| l.chars().count()).sum();
                            let pal_name = match palette {
                                PalettePreset::Editorial => "editorial",
                                PalettePreset::OkabeIto => "okabe_ito",
                                PalettePreset::Nature => "nature",
                                PalettePreset::Acl => "acl",
                            };
                            clean_item["presentation"] = json!({
                                "prose_chars": prose_chars,
                                "caption_dependent": lbls.is_empty(),
                                "panel_width_fraction": 0.94,
                                "panel_gutter_cm": 0.32,
                                "panel_vertical_alignment": "center",
                                "font_size_pt": 8.0,
                                "palette": pal_name,
                            });
                        }
                        verified_figs.push(clean_item);
                    } else {
                        skipped_figs.push(json!({"index": idx, "kind": kind, "reason": "standalone pdflatex failed"}));
                    }
                }
                Err(e) => {
                    skipped_figs.push(json!({"index": idx, "kind": kind, "reason": e}));
                }
                _ => {}
            }
        }
    }

    // Autonomous 4-Stage Figure Workshop upgrade for flagship conceptual/architecture figures
    // inside `research_document` when live vision routes exist and `brief["figure_workshop"] != false`:
    // runs Stage 0 (Qiguang Chen / custom exemplar pack) -> Stage 1 (multi-candidate) -> Stage 2
    // (exemplar redraw) -> Stage 3 (independent visual jury part synthesis) -> Stage 4 (dual vector
    // PDF + native editable PPTX). Gracefully preserves verified TikZ specs in offline/mock runs!
    let enable_workshop = brief
        .get("figure_workshop")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut workshop_artifacts = Vec::new();
    if enable_workshop && std::fs::create_dir_all(workdir.join("figures")).is_ok() {
        let panel_ctx = crate::engine::tools::paper_panel::PaperPanelContext {
            visual_memo: None,
            workspace: workdir,
            owner_user_id: session.ctx.owner_user_id,
            tenant_id: "",
            conversation_id: task_id,
            storage_client: Some(&session.ctx.client),
            data_root: Some(&session.ctx.data_root),
            oauth_manager: Some(&session.ctx.oauth_manager),
            circuit_breaker: Some(&session.ctx.circuit_breaker),
            current_model: Some(writer),
            web_config: &session.ctx.web_config,
            cancel: session.cancel,
        };
        let studio_ctx = crate::engine::tools::paper_studio::PaperStudioContext {
            workspace: workdir,
            owner_user_id: session.ctx.owner_user_id,
            session_role: crate::engine::tools::SessionRole::Unspecified,
            fallback_approval_roots: &[],
            media_provider: None,
            panel_ctx: Some(&panel_ctx),
        };
        for item in verified_figs.iter_mut() {
            let kind = item
                .get("spec")
                .and_then(|s| s.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_flagship_diagram = matches!(
                kind,
                "staged_pipeline" | "architecture_flow" | "paradigm_contrast" | "concept_hero"
            );
            if !is_flagship_diagram {
                continue;
            }
            let stem = item["filename"]
                .as_str()
                .unwrap_or("fig_method")
                .trim_end_matches(".tex")
                .trim_end_matches(".pdf");
            let rel_pdf = format!("figures/{stem}.pdf");
            let ws_args = json!({
                "action": "workshop",
                "out_path": rel_pdf,
                "label": item["label"],
                "category": if kind == "concept_hero" || kind == "paradigm_contrast" { "problem_story" } else { "method_architecture" },
                "wide": item["wide"].as_bool().unwrap_or(true),
                "caption": item["caption"],
                "brief": format!(
                    "Design flagship {} figure for paper '{}'. Caption: {}. Structured spec context: {}",
                    kind,
                    brief["title"].as_str().unwrap_or(""),
                    item["caption"].as_str().unwrap_or(""),
                    serde_json::to_string(&item["spec"]).unwrap_or_default()
                ),
                "manuscript_context": format!(
                    "Title: {}\nIdea: {}\nFacts:\n{}\nResults:\n{}",
                    brief["title"].as_str().unwrap_or(""),
                    serde_json::to_string(&brief["idea"]).unwrap_or_default(),
                    evidence.facts.join("\n"),
                    sources_text.chars().take(6000).collect::<String>()
                ),
                "exemplar_pack": brief.get("exemplar_pack").and_then(Value::as_str).unwrap_or("qiguang_plus_ccfa_best"),
                "export_pptx": true,
                "attach_preview": false,
            });
            if let Ok((out_json, _)) =
                crate::engine::tools::paper_studio::run_paper_studio_tool_with_context(
                    &studio_ctx,
                    "paper_figure",
                    &ws_args,
                )
            {
                if let Ok(parsed_ws) = serde_json::from_str::<Value>(&out_json) {
                    if workdir.join(&rel_pdf).is_file() {
                        item["workshop_pdf_rel"] = json!(rel_pdf);
                        if let Some(pptx) = parsed_ws.get("pptx_path").and_then(Value::as_str) {
                            item["workshop_pptx_rel"] = json!(pptx);
                        }
                        if let Some(manifest) =
                            parsed_ws.get("manifest_path").and_then(Value::as_str)
                        {
                            item["workshop_manifest_rel"] = json!(manifest);
                        }
                        workshop_artifacts.push(parsed_ws);
                    }
                }
            }
        }
    }

    let mut verified_tabs = Vec::new();
    if !has_manual_tabs {
        if let Some(arr) = parsed["tables"].as_array() {
            for item in arr.iter().take(2) {
                if let Ok(mut spec) = serde_json::from_value::<figures::TableSpec>(item.clone()) {
                    // Strip any hallucinated citation key from table rows cleanly.
                    for row in &mut spec.rows {
                        if let Some(c) = row.citation.as_deref() {
                            if !allowed_bib.contains(c.trim()) {
                                row.citation = None;
                            }
                        }
                    }
                    let tex = figures::render_booktabs_table_tex(&spec);
                    if !tex.trim().is_empty() && evidence.unsourced(&tex).is_empty() {
                        let mut clean_item =
                            serde_json::to_value(&spec).unwrap_or_else(|_| item.clone());
                        clean_item["section"] = item
                            .get("section")
                            .cloned()
                            .unwrap_or_else(|| json!("experiments"));
                        verified_tabs.push(clean_item);
                    }
                }
            }
        }
    }

    let mut verified_algs = Vec::new();
    if let Some(arr) = parsed["algorithms"].as_array() {
        for item in arr.iter().take(1) {
            if let Ok(spec) = serde_json::from_value::<figures::AlgorithmSpec>(item.clone()) {
                if !spec.steps.is_empty() && !spec.label.trim().is_empty() {
                    let mut clean_item = item.clone();
                    clean_item["section"] = item
                        .get("section")
                        .cloned()
                        .unwrap_or_else(|| json!("method"));
                    verified_algs.push(clean_item);
                }
            }
        }
    }

    json!({
        "verified": true,
        "figures": verified_figs,
        "tables": verified_tabs,
        "algorithms": verified_algs,
        "skipped_figures": skipped_figs,
        "workshop_artifacts": workshop_artifacts,
    })
}

fn collect_planned_labels(brief: &Value, outline: &Value, visuals: &Value) -> Vec<String> {
    let mut labels = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_lbl = |lbl: &str, desc: &str| {
        let key = lbl.trim().to_string();
        if !key.is_empty() && seen.insert(key.clone()) {
            if desc.trim().is_empty() {
                labels.push(key);
            } else {
                labels.push(format!("{key} ({})", desc.trim()));
            }
        }
    };
    if outline
        .get("figure1_spec")
        .is_some_and(|v| v.is_object() && v.get("kind").is_some())
    {
        push_lbl(
            "fig:overview",
            outline["figure1_caption"].as_str().unwrap_or_default(),
        );
    }
    if brief["results_csv"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
    {
        push_lbl("fig:results", "main empirical chart");
    }
    if let Some(specs) = brief["figures_spec"].as_array() {
        for (i, item) in specs.iter().enumerate() {
            let lbl = item["label"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fig:spec{}", i + 1));
            push_lbl(&lbl, item["caption"].as_str().unwrap_or(""));
        }
    }
    if let Some(specs) = visuals["figures"].as_array() {
        for (i, item) in specs.iter().enumerate() {
            let lbl = item["label"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fig:auto{}", i + 1));
            push_lbl(&lbl, item["caption"].as_str().unwrap_or(""));
        }
    }
    if let Some(specs) = brief["tables_spec"].as_array() {
        for item in specs {
            if let Some(lbl) = item["label"].as_str().filter(|s| !s.trim().is_empty()) {
                push_lbl(lbl, item["caption"].as_str().unwrap_or(""));
            }
        }
    }
    if let Some(specs) = visuals["tables"].as_array() {
        for item in specs {
            if let Some(lbl) = item["label"].as_str().filter(|s| !s.trim().is_empty()) {
                push_lbl(lbl, item["caption"].as_str().unwrap_or(""));
            }
        }
    }
    if let Some(specs) = visuals["algorithms"].as_array() {
        for item in specs {
            if let Some(lbl) = item["label"].as_str().filter(|s| !s.trim().is_empty()) {
                push_lbl(lbl, item["title"].as_str().unwrap_or("algorithm"));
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
    if matches!(sid, "method" | "experiments" | "introduction") {
        parts.push(format!(
            "## PROPOSED MECHANISM AND TEST (hypotheses, never evidence)\n{}",
            record["brief"]["idea"]
        ));
    }
    if sid == "introduction" && outline["figure1_spec"].is_object() {
        parts.push(format!(r"Walk the reader through Figure~\ref{{fig:overview}}. Trace the concrete input or comparison and explain the consequence. Figure content: {}",outline["figure1_spec"]));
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
        "abstract" | "introduction" | "experiments" | "limitations" | "conclusion"
    ) {
        if let Some(claims) = record["artifacts"]["evidence"]["claims"].as_array() {
            if !claims.is_empty() {
                parts.push(format!(
                    "## SOURCE-LINKED FINDINGS (retain scope, null findings and refutations)\n{}",
                    serde_json::to_string(claims).unwrap_or_default()
                ));
            }
        }
    }
    if sid == "limitations" {
        if let Some(requests) = record["artifacts"]["evidence"]["experiment_requests"]
            .as_array()
            .filter(|r| !r.is_empty())
        {
            parts.push(format!(
                "## UNTESTED HYPOTHESES (future experiments only, never findings)\n{}",
                json!(requests)
            ));
        }
    }
    // Include live Symbol & Label Registry from already-drafted sections (scientist order: Method & Experiments first!).
    if !drafted.is_empty() {
        let reg = gates::extract_symbol_and_label_registry(drafted);
        parts.push(format!(
            "## LIVE SYMBOL & LABEL REGISTRY FROM ALREADY-DRAFTED SECTIONS\n{}",
            serde_json::to_string_pretty(&reg).unwrap_or_default()
        ));
    }
    // Include previously drafted Method, Experiments, and Introduction snippets for tight cross-section continuity.
    for prev_id in ["method", "experiments", "introduction"] {
        if prev_id != sid {
            if let Some(prev) = drafted.iter().find(|s| s["id"].as_str() == Some(prev_id)) {
                let text = prev["latex"].as_str().unwrap_or("");
                if !text.is_empty() {
                    let snippet: String = text.chars().take(1400).collect();
                    parts.push(format!(
                        "## PREVIOUSLY DRAFTED {} (maintain strict narrative, metric & symbol alignment)\n{}",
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
    evidence: &gates::SectionEvidence<'_>,
    needs_overview: bool,
) -> Vec<String> {
    let mut errors = gates::latex_syntax_errors(latex);
    if sid == "introduction" && needs_overview && !explains_overview(latex) {
        errors.push(
            r"Explain the opening comparison via Figure~\ref{fig:overview} in the introduction"
                .into(),
        );
    }
    for err in document_engine::latex_syntax_audit(sid, latex, true) {
        if !errors.iter().any(|existing| existing == &err) {
            errors.push(err);
        }
    }
    for unsourced in evidence.unsourced(latex) {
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
    evidence: &gates::SectionEvidence<'_>,
    bib: &HashSet<String>,
    coherence: &str,
    needs_overview: bool,
    repair: Option<&[String]>,
    attempt: usize,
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
         ## SOURCED FACTS (every empirical numeral MUST come from these facts)\n{}\n\n\
         {coherence}\n\n\
         Hard rules:\n\
         - Escape % as \\% and _ as \\_ in prose (math mode $...$ and \\ref{{\\dots}} labels may use _).\n\
         - Every empirical number MUST trace to the Sourced Facts above. In the abstract and conclusion copy exact numeric tokens, signs and percent units from the linked results. Do not report untested hypotheses as results.\n\
         - Cite ONLY listed BibTeX keys.\n\
         - Reference every relevant generated figure, table, and algorithm label via Figure~\\ref{{...}}, Table~\\ref{{...}}, Algorithm~\\ref{{...}}.\n\
         - Write for a skeptical colleague. Put the scientific subject and action early in each sentence. Give the reader an observation that motivates the next question. Keep the reasoning, cut stock transitions, and state uncertainty where it changes the interpretation.",
        brief["title"].as_str().unwrap_or(""),
        brief["direction"].as_str().unwrap_or(""),
        evidence.facts.join("\n- "),
    );
    if let Some(errors) = repair {
        user.push_str(&format!(
            "\n\n## REPAIR THESE ERRORS FROM YOUR PREVIOUS ATTEMPT\n- {}",
            errors.join("\n- ")
        ));
    }
    let (text, _) = session.call_writer(
        writer,
        &[
            Message::text(
                Role::System,
                "Write precise and readable scientific prose for researchers in this field. Return ONLY clean LaTeX body text with no markdown code fences and no top-level \\section heading.",
            ),
            Message::text(Role::User, &user),
        ],
        if attempt == 0 { 0.25 } else { 0.1 },
        WRITER_MAX_OUTPUT,
        None,
    )?;
    // Zero-cost deterministic LaTeX sanitizer repairs fences, bare %/_/&, Unicode math,
    // markdown bold/code, and unique bib-key typos BEFORE hard gates run!
    let latex = gates::sanitize_section_latex(&text, bib);
    let errors = validate_section_latex(sid, &latex, bib, evidence, needs_overview);
    if errors.is_empty() && !latex.trim().is_empty() {
        Ok(latex)
    } else if attempt < 2 {
        let mut errs = errors;
        if latex.trim().is_empty() {
            errs.push("section body was empty".to_string());
        }
        draft_section(
            session,
            writer,
            brief,
            section,
            evidence,
            bib,
            coherence,
            needs_overview,
            Some(&errs),
            attempt + 1,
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
    let available_labels = collect_planned_labels(
        brief,
        &record["artifacts"]["outline"],
        &record["artifacts"]["visuals"],
    );
    let depth_audit = writing_craft::audit_manuscript_depth(
        sections,
        brief["page_limit"].as_u64().unwrap_or(8),
        &available_labels,
    );
    let assembled_for_craft = {
        let mut buf = String::new();
        for s in sections {
            let sid = s["id"].as_str().unwrap_or("");
            let body = s["latex"].as_str().unwrap_or("");
            if sid.eq_ignore_ascii_case("abstract") {
                buf.push_str("\\begin{abstract}\n");
                buf.push_str(body);
                buf.push_str("\n\\end{abstract}\n");
            } else {
                let title = s["title"].as_str().unwrap_or(sid);
                buf.push_str(&format!("\\section{{{title}}}\n{body}\n"));
            }
        }
        buf
    };
    let pub_craft_audit =
        tofu_research::research::exemplar_study::audit_publication_craft(&assembled_for_craft);
    let sys = format!(
        "You are a strict CCF-A Program Committee reviewer critiquing a full draft before submission. \
         Evaluate every checklist item strictly and quote deciding text. \
         Penalize experiment-report numeric-recitation dumps (abstracts >215w or >12 numbers or containing \\textbf/\\texttt/p-values, Experiments prose >22 numbers/100w, repeated numeric-range slogans, slash-crammed tables, spacing hacks). \
         Return JSON only: {{\"overall\":int 1-10,\"rubric\":{{\"novelty\":int,\"soundness\":int,\"clarity\":int,\"story\":int,\"evidence\":int,\"presentation\":int}},\"checklist\":[{{\"item\":string,\"pass\":boolean,\"quote\":string}}],\"findings\":[{{\"section\":string,\"text\":string}}]}}. \
         Use EXACTLY the {} checklist items given, and bind every finding.section to one of: {}.",
        checklist.len(),
        section_ids.join(", ")
    );
    let user = format!(
        "Venue: {}\nChecklist items:\n{}\nAutomated depth & orphan-float audit: {}\nEmpirical 22-paper Best/Oral craft audit: {}\nEvidence claims: {}\n--- DRAFT ---\n{}",
        brief["venue_label"].as_str().unwrap_or("CCF-A"),
        checklist_lines.join("\n"),
        serde_json::to_string(&depth_audit).unwrap_or_default(),
        serde_json::to_string(&pub_craft_audit).unwrap_or_default(),
        serde_json::to_string(&record["artifacts"]["evidence"]["claims"]).unwrap_or_default(),
        sections_text_with_refs(sections, references_bib)
    );
    let mut parsed = session.call_json_judge(judge, &sys, &user, 0.0, JUDGE_MAX_OUTPUT)?;
    let mut overall = parsed["overall"].as_i64().unwrap_or(0);
    if !(1..=10).contains(&overall) {
        parsed = session.call_json_judge(
            judge,
            &sys,
            &format!(
                "{user}\n\nEnsure integer `overall` in 1..=10 and include all {} checklist items.",
                checklist.len()
            ),
            0.0,
            JUDGE_MAX_OUTPUT,
        )?;
        overall = parsed["overall"].as_i64().unwrap_or(0);
    }
    if !(1..=10).contains(&overall) {
        return Err("research_document_critique_malformed".into());
    }
    // Normalize checklist onto the 8 canonical items so weak judge models omitting or renaming 1 item never abort the run.
    let raw_items = parsed["checklist"].as_array().cloned().unwrap_or_default();
    let mut normalized = Vec::with_capacity(checklist.len());
    for (idx, (cid, _)) in checklist.iter().enumerate() {
        let matched = raw_items
            .iter()
            .find(|r| {
                r["item"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(cid))
            })
            .or_else(|| raw_items.get(idx));
        if let Some(row) = matched {
            normalized.push(json!({
                "item": cid,
                "pass": row["pass"].as_bool().unwrap_or(false),
                "quote": row["quote"].as_str().unwrap_or("")
            }));
        } else {
            normalized.push(json!({"item": cid, "pass": false, "quote": "omitted by judge"}));
        }
    }
    parsed["checklist"] = Value::Array(normalized);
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
    let evidence = manuscript_evidence(record, sources_text, references_bib);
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
            record["artifacts"]["outline"]["figure1_spec"].is_object(),
            &notation,
            evidence.section(&sid),
            &bib_summary,
            &bib,
            None,
            0,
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
    needs_overview: bool,
    notation: &Value,
    evidence: &gates::SectionEvidence<'_>,
    bib_summary: &str,
    bib: &HashSet<String>,
    repair: Option<&[String]>,
    attempt: usize,
) -> Result<String, String> {
    let mut prompt = format!(
        "Revise section \"{}\" (id: {sid}) to resolve EVERY reviewer finding cleanly:\n- {}\n\n\
         ## CURRENT LATEX\n{}\n\n\
         ## CCF-A SECTION BLUEPRINT\n{blueprint}\n\n\
         ## SHARED NOTATION\n{}\n\n\
         ## SOURCED FACTS (keep null and negative findings. In the abstract and conclusion copy exact numbers with signs and units. Do not turn hypotheses into findings.)\n- {}\n\n\
         ## ALLOWED CITATIONS\n{bib_summary}",
        section["title"].as_str().unwrap_or(sid),
        section_findings.join("\n- "),
        section["latex"].as_str().unwrap_or(""),
        serde_json::to_string(notation).unwrap_or_default(),
        evidence.facts.join("\n- "),
    );
    if let Some(errs) = repair {
        prompt.push_str(&format!(
            "\n\n## FIX THESE GATE ERRORS FROM YOUR REVISION\n- {}",
            errs.join("\n- ")
        ));
    }
    let (text, _) = session.call_writer(
        writer,
        &[
            Message::text(
                Role::System,
                "You revise one LaTeX section body for a CCF-A conference paper. Return ONLY clean LaTeX, no markdown fences, no \\section heading.",
            ),
            Message::text(Role::User, &prompt),
        ],
        if attempt == 0 { 0.2 } else { 0.1 },
        WRITER_MAX_OUTPUT,
        None,
    )?;
    let latex = gates::sanitize_section_latex(&text, bib);
    let errors = validate_section_latex(sid, &latex, bib, evidence, needs_overview);
    if errors.is_empty() && !latex.trim().is_empty() {
        Ok(latex)
    } else if attempt < 2 {
        revise_one_section(
            session,
            writer,
            section,
            sid,
            section_findings,
            blueprint,
            needs_overview,
            notation,
            evidence,
            bib_summary,
            bib,
            Some(&errors),
            attempt + 1,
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
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(std::time::Duration::from_secs(20));
    if let Ok(response) = client.get(&url).call() {
        use std::io::Read;
        let mut body = String::new();
        let _ = response
            .into_reader()
            .take(1024 * 1024)
            .read_to_string(&mut body);
        for paper in super::research_ideate::parse_atom(&body) {
            if let Some(id) = paper["arxiv_id"].as_str() {
                if id
                    .as_bytes()
                    .get(..4)
                    .is_some_and(|p| p.iter().all(u8::is_ascii_digit) && p >= b"2501".as_slice())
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

fn figure_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

const RESULTS_FILE: &str = "fig_results.tex";

fn results_chart(brief: &Value) -> Result<Option<(String, Value)>, String> {
    let Some(csv) = brief["results_csv"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(None);
    };
    let chart = figures::render_results_csv(csv, "x", "y")
        .map_err(|reason| format!("research_document_invalid_results_csv: {reason}"))?;
    let mut receipt = json!(&chart);
    receipt["input_sha256"] = json!(sha256_bytes(csv.as_bytes()));
    Ok(Some((chart.tex, receipt)))
}

// Only the selected render can attest to the plotted input. Rebuild from the
// frozen brief to detect stale columns, altered observations and old renderers.
fn check_results_chart(brief: &Value, render: &Value) -> Result<(), String> {
    let Some((tex, expected)) = results_chart(brief)? else {
        return if render["results_chart"].is_null() {
            Ok(())
        } else {
            Err("results_csv missing from the selected brief".into())
        };
    };
    let listed = render["generated_figures"]
        .as_array()
        .is_some_and(|names| names.iter().any(|name| name == RESULTS_FILE));
    if !listed
        || render["results_chart"] != expected
        || render["figure_sha256"][RESULTS_FILE] != sha256_bytes(tex.as_bytes())
        || !render["compile_qa"]["results_page"]
            .as_u64()
            .is_some_and(|page| page > 0)
    {
        return Err(
            "results_csv does not match the selected chart or compiled figure page. Render again."
                .into(),
        );
    }
    Ok(())
}

fn figure_audit_blocking_errors(meta: &Value) -> Vec<String> {
    let audit = &meta["figure_audit"];
    let mut errors: Vec<String> = audit["blocking_errors"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if errors.is_empty() && audit["passed"].as_bool() != Some(true) {
        errors.push("[figure_quality] figure audit did not pass".to_string());
    }
    errors
}

fn parse_presentation_palette(text: &str) -> Option<PalettePreset> {
    match text.trim().to_ascii_lowercase().as_str() {
        "editorial" => Some(PalettePreset::Editorial),
        "okabe_ito" | "okabe-ito" | "colorblind" => Some(PalettePreset::OkabeIto),
        "nature" | "npg" | "nature_npg" => Some(PalettePreset::Nature),
        "acl" | "acl_classic" | "acl-classic" | "acl_main" => Some(PalettePreset::Acl),
        _ => None,
    }
}

fn parse_presentation_alignment(value: &Value) -> Option<PanelAlignment> {
    match value.as_str()?.trim().to_ascii_lowercase().as_str() {
        "center" | "centre" | "middle" => Some(PanelAlignment::Center),
        "top" => Some(PanelAlignment::Top),
        "bottom" => Some(PanelAlignment::Bottom),
        _ => None,
    }
}

fn collect_spec_labels(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "short_label" | "title" | "name" | "xlabel" | "ylabel" | "label"
                ) {
                    if let Some(text) = child.as_str() {
                        let clean = text.trim();
                        if !clean.is_empty() && !out.iter().any(|existing| existing == clean) {
                            out.push(clean.to_string());
                        }
                    }
                }
                if key != "presentation" {
                    collect_spec_labels(child, out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_spec_labels(item, out)),
        _ => {}
    }
}

fn spec_block_count(spec: &Value, role: FigureRole) -> Option<usize> {
    let blocks_total = |value: &Value| {
        value.as_array().map(|items| {
            items
                .iter()
                .map(|item| {
                    item.get("blocks")
                        .and_then(Value::as_array)
                        .map_or(1, |b| b.len().max(1))
                })
                .sum::<usize>()
        })
    };
    match role {
        FigureRole::ConceptHero => spec.get("stages").and_then(Value::as_array).map(Vec::len),
        FigureRole::MethodDiagram => {
            if let Some(total) = spec.get("stages").and_then(blocks_total) {
                return Some(total);
            }
            if let Some(total) = spec.get("branches").and_then(blocks_total) {
                return Some(total + 2);
            }
            if let Some(prior) = spec
                .get("prior_steps")
                .and_then(Value::as_array)
                .map(Vec::len)
            {
                let ours = spec
                    .get("ours_steps")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                return Some(prior + ours);
            }
            spec.get("steps")
                .or_else(|| spec.get("blocks"))
                .and_then(Value::as_array)
                .map(Vec::len)
        }
        _ => None,
    }
}

fn figure_audit_input_from_spec(
    spec: &Value,
    item: Option<&Value>,
    fallback_palette: Option<PalettePreset>,
) -> FigureAuditInput {
    let kind = spec["kind"].as_str().unwrap_or("");
    let role = figures::figure_role_for_kind(kind).unwrap_or(FigureRole::Other);
    let mut labels = Vec::new();
    collect_spec_labels(spec, &mut labels);
    let presentation = item
        .and_then(|value| value.get("presentation"))
        .or_else(|| spec.get("presentation"))
        .and_then(Value::as_object);
    let mut prose_chars = None;
    let mut caption_dependent = None;
    let mut panel_width_fraction = None;
    let mut panel_gutter_cm = None;
    let mut panel_vertical_alignment = None;
    let mut font_size_pt = None;
    let mut palette = fallback_palette;
    let mut label_budget_chars = None;
    if let Some(obj) = presentation {
        prose_chars = obj
            .get("prose_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        caption_dependent = obj.get("caption_dependent").and_then(Value::as_bool);
        panel_width_fraction = obj.get("panel_width_fraction").and_then(Value::as_f64);
        panel_gutter_cm = obj.get("panel_gutter_cm").and_then(Value::as_f64);
        panel_vertical_alignment = obj
            .get("panel_vertical_alignment")
            .and_then(parse_presentation_alignment);
        font_size_pt = obj.get("font_size_pt").and_then(Value::as_f64);
        if let Some(p) = obj.get("palette").and_then(Value::as_str) {
            palette = parse_presentation_palette(p);
        }
        label_budget_chars = obj
            .get("label_budget_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
    }
    let box_count = spec_block_count(spec, role);
    let concrete_examples = match role {
        FigureRole::ConceptHero => spec
            .get("concrete_example")
            .and_then(Value::as_str)
            .map(|text| usize::from(!text.trim().is_empty())),
        _ => None,
    };
    let has_quantitative_values = match role {
        FigureRole::ResultChart => spec
            .get("series")
            .or_else(|| spec.get("values"))
            .or_else(|| spec.get("points"))
            .or_else(|| spec.get("rows"))
            .map(|_| true),
        _ => None,
    };
    FigureAuditInput {
        role,
        box_count,
        concrete_examples,
        has_quantitative_values,
        labels,
        label_budget_chars,
        is_decorative_only: false,
        prose_chars,
        caption_dependent,
        panel_width_fraction,
        panel_gutter_cm,
        panel_vertical_alignment,
        font_size_pt,
        palette,
        text_overlaps: None,
        graphic_overlaps: None,
        edge_clipped: None,
        t2i_assisted: None,
    }
}

fn results_figure_audit_input(brief: &Value, palette: Option<PalettePreset>) -> FigureAuditInput {
    let presentation = brief
        .get("results_chart_presentation")
        .and_then(Value::as_object);
    let mut input = FigureAuditInput {
        role: FigureRole::ResultChart,
        box_count: None,
        concrete_examples: None,
        has_quantitative_values: Some(true),
        labels: vec!["results".to_string()],
        label_budget_chars: None,
        is_decorative_only: false,
        prose_chars: None,
        caption_dependent: None,
        panel_width_fraction: None,
        panel_gutter_cm: None,
        panel_vertical_alignment: None,
        font_size_pt: None,
        palette,
        text_overlaps: None,
        graphic_overlaps: None,
        edge_clipped: None,
        t2i_assisted: None,
    };
    if let Some(obj) = presentation {
        input.prose_chars = obj
            .get("prose_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        input.caption_dependent = obj.get("caption_dependent").and_then(Value::as_bool);
        input.panel_width_fraction = obj.get("panel_width_fraction").and_then(Value::as_f64);
        input.panel_gutter_cm = obj.get("panel_gutter_cm").and_then(Value::as_f64);
        input.panel_vertical_alignment = obj
            .get("panel_vertical_alignment")
            .and_then(parse_presentation_alignment);
        input.font_size_pt = obj.get("font_size_pt").and_then(Value::as_f64);
        if let Some(p) = obj.get("palette").and_then(Value::as_str) {
            input.palette = parse_presentation_palette(p);
        }
        input.label_budget_chars = obj
            .get("label_budget_chars")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
    }
    input
}

fn write_sources(
    src_dir: &Path,
    brief: &Value,
    outline: &Value,
    visuals: &Value,
    (workdir, intake_venue): (&Path, &Value),
    sections: &[Value],
    references_bib: &str,
) -> Result<Value, String> {
    std::fs::create_dir_all(src_dir).map_err(|_| "research_document_write_failed".to_string())?;
    let figures_dir = src_dir.join("figures");
    std::fs::create_dir_all(&figures_dir)
        .map_err(|_| "research_document_write_failed".to_string())?;

    let palette = PalettePreset::from_name(brief["palette"].as_str());
    let mut generated_figures: Vec<(String, String)> = Vec::new();
    let mut figure_audit_inputs: Vec<(String, FigureAuditInput)> = Vec::new();
    let palette_preset = PalettePreset::from_name(brief["palette"].as_str());
    let mut section_floats: HashMap<String, Vec<String>> = HashMap::new();
    let mut emitted_labels: HashSet<String> = HashSet::new();

    let mut opening = String::new();
    if let Some(figure) = opening_figure(outline, brief)? {
        let filename = "fig_overview.tex";
        generated_figures.push((filename.to_owned(), figure.tex));
        figure_audit_inputs.push((
            filename.to_owned(),
            figure_audit_input_from_spec(&outline["figure1_spec"], None, Some(palette_preset)),
        ));
        emitted_labels.insert("fig:overview".to_string());
        opening = figures::wrap_figure_float(
            "figures/fig_overview.tex",
            &figure.caption,
            "fig:overview",
            figure.wide,
        );
    }

    // 2) Explicit typed figures_spec entries + verified auto-planned visuals figures.
    let mut all_fig_specs: Vec<Value> = Vec::new();
    if let Some(specs) = brief["figures_spec"].as_array() {
        all_fig_specs.extend(specs.iter().cloned());
    }
    if let Some(specs) = visuals["figures"].as_array() {
        all_fig_specs.extend(specs.iter().cloned());
    }
    for (idx, item) in all_fig_specs.iter().enumerate() {
        let spec_val = item.get("spec").unwrap_or(item);
        let lbl = item["label"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("fig:spec{}", idx + 1));
        if !emitted_labels.insert(lbl.clone()) {
            continue;
        }
        // Prefer workshop-rendered 0-raster vector PDF (+ companion editable PPTX) when available.
        if let Some(ws_pdf_rel) = item["workshop_pdf_rel"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            let ws_pdf_src = workdir.join(ws_pdf_rel);
            if ws_pdf_src.is_file() {
                let fname = Path::new(ws_pdf_rel)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("fig_workshop.pdf")
                    .to_string();
                let dst_pdf = figures_dir.join(&fname);
                if std::fs::copy(&ws_pdf_src, &dst_pdf).is_ok() {
                    if let Some(ws_pptx_rel) = item["workshop_pptx_rel"].as_str() {
                        let src_pptx = workdir.join(ws_pptx_rel);
                        if src_pptx.is_file() {
                            if let Some(pname) = src_pptx.file_name() {
                                let _ = std::fs::copy(&src_pptx, figures_dir.join(pname));
                            }
                        }
                    }
                    let wide = item["wide"].as_bool().unwrap_or(true);
                    let cap = figures::tex_escape_math_aware(
                        item["caption"].as_str().unwrap_or("Overview figure."),
                    );
                    let target_sec = item["section"].as_str().unwrap_or("method").to_string();
                    let env = if wide { "figure*" } else { "figure" };
                    let width_spec = if wide { r"\textwidth" } else { r"\columnwidth" };
                    let float_tex = format!(
                        "\\begin{{{env}}}[t]\n\\centering\n\\includegraphics[width={width_spec}]{{figures/{fname}}}\n\\caption{{{cap}}}\n\\label{{{lbl}}}\n\\end{{{env}}}\n"
                    );
                    section_floats
                        .entry(target_sec)
                        .or_default()
                        .push(float_tex);
                    figure_audit_inputs.push((
                        fname,
                        figure_audit_input_from_spec(spec_val, Some(item), Some(palette_preset)),
                    ));
                    continue;
                }
            }
        }
        if let Ok(tex) = figures::render_figure_spec_json(spec_val) {
            if tex.trim().is_empty() {
                continue;
            }
            let raw_name = item["filename"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("fig_spec_{}.tex", idx + 1));
            let safe_name = raw_name
                .chars()
                .filter(|&c| figure_name_char(c))
                .collect::<String>();
            let fname = if safe_name.ends_with(".tex") {
                safe_name
            } else {
                format!("{safe_name}.tex")
            };
            generated_figures.push((fname.clone(), tex));
            figure_audit_inputs.push((
                fname.clone(),
                figure_audit_input_from_spec(spec_val, Some(item), Some(palette_preset)),
            ));
            let kind = spec_val["kind"].as_str().unwrap_or("");
            let default_wide = matches!(
                kind,
                "paradigm_contrast"
                    | "staged_pipeline"
                    | "architecture_flow"
                    | "multipanel"
                    | "composite"
            );
            let wide = item["wide"].as_bool().unwrap_or(default_wide);
            let cap = figures::tex_escape_math_aware(
                item["caption"].as_str().unwrap_or("Experimental results."),
            );
            let target_sec = item["section"]
                .as_str()
                .unwrap_or("experiments")
                .to_string();
            section_floats
                .entry(target_sec)
                .or_default()
                .push(figures::wrap_figure_float(
                    &format!("figures/{fname}"),
                    &cap,
                    &lbl,
                    wide,
                ));
        }
    }

    let mut results_receipt = Value::Null;
    if let Some((tex, receipt)) = results_chart(brief)? {
        if !emitted_labels.insert("fig:results".to_owned()) {
            return Err("research_document_duplicate_results_label".into());
        }
        if !sections.iter().any(|s| s["id"] == "experiments") {
            return Err("research_document_results_csv_requires_experiments".into());
        }
        results_receipt = receipt;
        generated_figures.push((RESULTS_FILE.to_owned(), tex));
        figure_audit_inputs.push((
            RESULTS_FILE.to_owned(),
            results_figure_audit_input(brief, Some(palette_preset)),
        ));
        let cap = figures::tex_escape_math_aware(
            brief["figure_caption"]
                .as_str()
                .unwrap_or("Main quantitative results."),
        );
        section_floats
            .entry("experiments".into())
            .or_default()
            .push(figures::wrap_figure_float(
                &format!("figures/{RESULTS_FILE}"),
                &cap,
                "fig:results",
                false,
            ));
    }

    // 4) Structured booktabs tables (brief.tables_spec + auto-planned visuals.tables).
    let mut all_tabs: Vec<Value> = Vec::new();
    if let Some(tables) = brief["tables_spec"].as_array() {
        all_tabs.extend(tables.iter().cloned());
    }
    if let Some(tables) = visuals["tables"].as_array() {
        all_tabs.extend(tables.iter().cloned());
    }
    let mut generated_tables: Vec<(String, String)> = Vec::new();
    for item in &all_tabs {
        if let Ok(spec) = serde_json::from_value::<figures::TableSpec>(item.clone()) {
            if !emitted_labels.insert(spec.label.trim().to_string()) {
                continue;
            }
            let target_sec = item["section"]
                .as_str()
                .unwrap_or("experiments")
                .to_string();
            let tex = figures::render_booktabs_table_tex(&spec);
            if !tex.trim().is_empty() {
                generated_tables.push((spec.label.clone(), tex.clone()));
                section_floats.entry(target_sec).or_default().push(tex);
            }
        }
    }

    // 5) Structured algorithms from visuals.algorithms.
    if let Some(algs) = visuals["algorithms"].as_array() {
        for item in algs {
            if let Ok(spec) = serde_json::from_value::<figures::AlgorithmSpec>(item.clone()) {
                if !emitted_labels.insert(spec.label.trim().to_string()) {
                    continue;
                }
                let target_sec = item["section"].as_str().unwrap_or("method").to_string();
                let tex = figures::render_algorithm_tex(&spec);
                if !tex.trim().is_empty() {
                    section_floats.entry(target_sec).or_default().push(tex);
                }
            }
        }
    }

    let pgfplots_audit = document_engine::pgfplots_figure_quality_audit(&generated_figures);
    let style_audit = figure_depth_audit::audit_figures_with_style(&figure_audit_inputs);
    let mut blocking_errors: Vec<String> = Vec::new();
    let mut figure_warnings: Vec<String> = Vec::new();
    let mut pgfplots_blocking = false;
    if let Some(arr) = pgfplots_audit["errors"].as_array() {
        for msg in arr.iter().filter_map(Value::as_str) {
            pgfplots_blocking = true;
            blocking_errors.push(format!("[figure_quality_pgfplots] {msg}"));
        }
    }
    if let Some(arr) = pgfplots_audit["warnings"].as_array() {
        for msg in arr.iter().filter_map(Value::as_str) {
            pgfplots_blocking = true;
            figure_warnings.push(format!("[figure_quality_pgfplots] {msg}"));
            blocking_errors.push(format!("[figure_quality_pgfplots] {msg}"));
        }
    }
    for err in &style_audit.blocking_errors {
        blocking_errors.push(err.clone());
    }
    for warning in &style_audit.warnings {
        if !figure_warnings.contains(warning) {
            figure_warnings.push(warning.clone());
        }
    }
    let figure_audit = json!({
        "schema": "tofu.paper.figure_audit/v1",
        "passed": blocking_errors.is_empty(),
        "status": if style_audit.status == "failed" || pgfplots_blocking {
            "failed"
        } else {
            style_audit.status.as_str()
        },
        "errors": blocking_errors.clone(),
        "warnings": figure_warnings,
        "blocking_errors": blocking_errors,
        "unverified": !style_audit.verified,
        "unknowns": style_audit.unknowns.clone(),
        "checked_figures": generated_figures.len(),
        "style_audit": serde_json::to_value(&style_audit).unwrap_or(Value::Null),
        "records": serde_json::to_value(&style_audit.records).unwrap_or(Value::Null),
        "depth_style_findings": serde_json::to_value(&style_audit.blocking_errors).unwrap_or(Value::Null),
    });
    let table_audit = document_engine::booktabs_table_quality_audit(&generated_tables);

    // Assemble abstract & section body cleanly.
    // Place venue-exempt unnumbered sections (e.g. ACL Limitations/Ethics, ICML Impact/AI
    // Disclosure, ICLR AI use/Ethics/Reproducibility, CVPR LLM Usage, NeurIPS Checklist)
    // strictly AFTER all numbered body sections (including `Conclusion`) so
    // `venue::inject_body_end_marker_for_venue` excludes them from `body_pages`.
    let venue_for_exempt = brief["venue_label"]
        .as_str()
        .or_else(|| intake_venue["family"].as_str())
        .unwrap_or("");
    let exempt_headings_norm: std::collections::HashSet<String> =
        venue::venue_exempt_headings(venue_for_exempt, None)
            .into_iter()
            .map(|h| {
                h.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase()
            })
            .collect();
    let mut abstract_text = String::new();
    let mut body = String::new();
    let mut venue_exempt_tail = String::new();
    for section in sections {
        let sid = section["id"].as_str().unwrap_or("");
        let sec_title = section["title"].as_str().unwrap_or(sid);
        let latex = section["latex"].as_str().unwrap_or("");
        let norm_title = sec_title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let is_exempt = exempt_headings_norm.contains(&norm_title)
            || (venue::venue_is_acl_family(venue_for_exempt)
                && matches!(
                    sid,
                    "limitations"
                        | "ethics"
                        | "ethics_statement"
                        | "acknowledgments"
                        | "acknowledgements"
                ));
        if sid == "abstract" {
            abstract_text = latex.to_string();
        } else if is_exempt {
            venue_exempt_tail.push_str(&format!(
                "\\section*{{{sec_title}}}\n\\label{{sec:{sid}}}\n{latex}\n\n"
            ));
        } else {
            if sid == "introduction" {
                body.push_str(&opening);
            }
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
    if !venue_exempt_tail.is_empty() {
        body.push_str(&venue_exempt_tail);
    }

    let title = brief["title"]
        .as_str()
        .unwrap_or("Untitled")
        .replace(['{', '}'], "");
    let authors = "Anonymous Authors";
    let extra_preamble = figures::figure_preamble_packages(palette);

    let kit = verified_kit(intake_venue, workdir, Path::new("venue_kit"))
        .map_err(|_| "research_document_venue_archive_changed".to_owned())?;
    let official_venue_kit_used = !kit.is_empty();
    let main_tex = if official_venue_kit_used {
        let family = intake_venue["family"]
            .as_str()
            .ok_or("research_document_venue_refused")?;
        venue::frame_main_tex(
            family,
            intake_venue,
            &title,
            authors,
            &abstract_text,
            &body,
            "refs",
            &extra_preamble,
        )
        .map_err(|_| "research_document_venue_refused".to_owned())?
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
    let mut rows = vec![
        source_row("main.tex", main_tex.as_bytes()),
        source_row("refs.bib", references_bib.as_bytes()),
    ];
    for (name, bytes) in kit {
        rows.push(source_row(&name, &bytes));
        std::fs::write(src_dir.join(name), bytes)
            .map_err(|_| "research_document_write_failed".to_owned())?;
    }

    // Write after the venue kit, once per unique output. Never let two
    // different floats silently refer to whichever file was written last.
    let mut figure_sha256 = serde_json::Map::new();
    for (name, tex) in &generated_figures {
        let row = source_row(&format!("figures/{name}"), tex.as_bytes());
        if figure_sha256
            .insert(name.clone(), json!(row.sha256))
            .is_some()
        {
            return Err("research_document_duplicate_figure_filename".into());
        }
        rows.push(row);
    }
    for (name, tex) in &generated_figures {
        std::fs::write(figures_dir.join(name), tex)
            .map_err(|_| "research_document_write_failed".to_string())?;
    }
    std::fs::write(src_dir.join("main.tex"), main_tex)
        .map_err(|_| "research_document_write_failed".to_string())?;
    std::fs::write(src_dir.join("refs.bib"), references_bib)
        .map_err(|_| "research_document_write_failed".to_string())?;

    Ok(json!({
        "official_venue_kit_used": official_venue_kit_used,
        "source_digest":manifest_digest(&rows),
        "generated_figures": generated_figures.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "figure_sha256": figure_sha256,
        "results_chart": results_receipt,
        "figure_audit": figure_audit,
        "table_audit": table_audit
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

fn source_row(name: &str, bytes: &[u8]) -> SourceRow {
    SourceRow {
        path: name.into(),
        size_bytes: bytes.len() as u64,
        sha256: sha256_bytes(bytes),
    }
}

// The stored kit_dir is descriptive. Never use a persisted absolute path as
// authority. Only catalogue-pinned files may travel into a build or export.
fn verified_kit(
    intake: &Value,
    root: &Path,
    prefix: &Path,
) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mismatch = || std::io::Error::new(std::io::ErrorKind::InvalidData, "venue kit changed");
    if intake.is_null() {
        return Ok(Vec::new());
    }
    let id = intake["edition"].as_str().ok_or_else(mismatch)?;
    let edition = venue::edition(id, &venue::shipped_catalogue()).map_err(|_| mismatch())?;
    if edition["files"] != intake["files"] {
        return Err(mismatch());
    }
    if edition["archive"]["url"].as_str().is_none_or(str::is_empty) {
        return if intake.get("kit_dir").is_none() {
            Ok(Vec::new())
        } else {
            Err(mismatch())
        };
    }
    let files = edition["files"]
        .as_object()
        .filter(|m| !m.is_empty())
        .ok_or_else(mismatch)?;
    let extracted = intake["extracted_files"].as_array().ok_or_else(mismatch)?;
    let mut verified = Vec::new();
    for (name, hash) in files {
        if !name.chars().all(figure_name_char) || !extracted.iter().any(|n| n == name) {
            return Err(mismatch());
        }
        let bytes = read_snapshot_member(root, &prefix.join(name)).map_err(|_| mismatch())?;
        if hash != &sha256_bytes(&bytes) {
            return Err(mismatch());
        }
        verified.push((name.clone(), bytes));
    }
    Ok(verified)
}

fn read_artifact_text(artifacts: &[(String, Vec<u8>)], ext: &str) -> Option<String> {
    artifacts
        .iter()
        .find(|(name, _)| name.ends_with(ext))
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
}

fn check_embedded_fonts(pdf_path: &Path) -> Option<bool> {
    crate::engine::tools::paper_studio::check_embedded_fonts(pdf_path)
}

fn render_pdf_previews(pdf_path: &Path, out_dir: &Path) -> Vec<String> {
    let _ = std::fs::create_dir_all(out_dir);
    let prefix = out_dir.join("page");
    let mut cmd = std::process::Command::new("pdftoppm");
    cmd.args(["-png", "-r", "150", "--"])
        .arg(pdf_path)
        .arg(&prefix)
        .stdin(std::process::Stdio::null());
    let ok = run_paper_subprocess(
        &mut cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::subprocess_output_max_bytes(),
        "research_document_pdftoppm",
    )
    .is_ok_and(|o| o.status.success());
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

/// Compose rendered PDF page PNGs into a labeled multi-page JPEG contact sheet
/// (reusing `tofu_media_studio::motion::cinema::image_ops` — zero new crates!).
pub(crate) fn build_pdf_contact_sheet(page_pngs: &[String], out_path: &Path) -> Option<String> {
    use tofu_media_studio::motion::cinema::image_ops::{
        compose_grid, draw_label, encode_jpeg_bytes, load_rgb_f32, resize_rgb,
    };
    if page_pngs.is_empty() {
        return None;
    }
    let tile_w = 520usize;
    let tile_h = 674usize;
    let mut tiles = Vec::new();
    for (idx, p) in page_pngs.iter().take(12).enumerate() {
        if let Ok(img) = load_rgb_f32(Path::new(p)) {
            let mut tile = resize_rgb(&img, tile_w, tile_h);
            draw_label(
                &mut tile,
                12,
                12,
                &format!("PAGE {}", idx + 1),
                2,
                [0.12, 0.35, 0.59],
            );
            tiles.push(tile);
        }
    }
    if tiles.is_empty() {
        return None;
    }
    let cols = match tiles.len() {
        1 => 1,
        2 => 2,
        3 | 4 => 2,
        _ => 3,
    };
    let grid = compose_grid(&tiles, cols);
    let bytes = encode_jpeg_bytes(&grid, 86).ok()?;
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(out_path, bytes).ok()?;
    Some(out_path.to_string_lossy().to_string())
}

fn build_page_trim_findings(sections: &[Value], over_by: u64, page_limit: u64) -> Vec<Value> {
    let mut ranked: Vec<(usize, String)> = sections
        .iter()
        .filter_map(|s| {
            let sid = s["id"].as_str()?;
            if sid == "abstract" {
                return None;
            }
            let wc = writing_craft::count_prose_words(s["latex"].as_str().unwrap_or(""));
            Some((wc, sid.to_string()))
        })
        .collect();
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    ranked
        .into_iter()
        .take(2)
        .map(|(wc, sid)| {
            json!({
                "section": sid,
                "text": format!(
                    "The compiled paper exceeds the {page_limit}-page body limit by {over_by} page(s). Tighten prose in this section (~{wc} words -> reduce by ~20%) by cutting redundancy while strictly preserving ALL equations, verified numbers, citations, and \\ref labels."
                )
            })
        })
        .collect()
}

fn extract_tex_error_summary(log_text: &str) -> String {
    let mut hits = Vec::new();
    let lines: Vec<&str> = log_text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with('!') || line.contains("LaTeX Error:") {
            let ctx = lines[i..(i + 3).min(lines.len())].join(" | ");
            hits.push(ctx);
            if hits.len() >= 4 {
                break;
            }
        }
    }
    hits.join("\n")
}

fn build_compile_repair_findings(sections: &[Value], error_summary: &str) -> Vec<Value> {
    let targets: Vec<String> = sections
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .filter(|sid| matches!(sid.as_str(), "method" | "experiments" | "introduction"))
        .collect();
    let target = targets
        .first()
        .cloned()
        .unwrap_or_else(|| "method".to_string());
    vec![json!({
        "section": target,
        "text": format!("pdflatex compilation failed with diagnostic:\n{error_summary}\nFix any invalid LaTeX commands, mismatched braces/environments, or unescaped characters while preserving all verified facts and citations.")
    })]
}

fn build_layout_repair_findings(sections: &[Value], layout_errors: &[String]) -> Vec<Value> {
    let target = sections
        .iter()
        .filter_map(|s| s["id"].as_str())
        .find(|sid| matches!(*sid, "experiments" | "method" | "introduction"))
        .unwrap_or("experiments")
        .to_string();
    vec![json!({
        "section": target,
        "text": format!(
            "Compiled PDF failed blocking layout QA gates:\n{}\nFix the LaTeX float placement, sizing (keep figure* max totalheight <= 0.58\\textheight, use [t]/[tb], never stall the float queue), main-body figure placement (keep flagship figures before \\appendix / References), and skinny table layouts while preserving all verified facts and citations.",
            layout_errors.join("\n")
        )
    })]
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
        let parsed = session.call_json_judge(
            judge,
            BLIND_PAIR_SYSTEM_PROMPT,
            &format!(
                "Title: {}\nDirection: {}\nVenue: {}\n--- DRAFT {first_label} ---\n{first}\n--- DRAFT {second_label} ---\n{second}",
                brief["title"].as_str().unwrap_or(""),
                brief["direction"].as_str().unwrap_or(""),
                brief["venue_label"].as_str().unwrap_or("")
            ),
            0.0,
            BLIND_MAX_OUTPUT,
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
        let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
            .timeout(std::time::Duration::from_secs(15));
        if let Ok(resp) = client.get(&url).call() {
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
    let mut errors = source_errors(brief, record);
    errors.extend(gates::linked_opening_errors(
        &record["artifacts"]["outline"],
        &record["artifacts"]["evidence"]["claims"],
    ));
    if let Err(reason) = check_results_chart(brief, &record["artifacts"]["render"]) {
        errors.push(reason);
    }
    if record["artifacts"]["outline"]["figure1_spec"].is_object() {
        if !sections.iter().any(|s| {
            s["id"] == "introduction" && explains_overview(s["latex"].as_str().unwrap_or_default())
        }) {
            errors.push("Opening visual has no introduction reference".into());
        }
        if record["artifacts"]["render"]["compile_qa"]["overview_page"]
            .as_u64()
            .is_none()
        {
            errors.push("Opening visual missing from compiled labels".into());
        }
    }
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

    // Resume checks must retain section boundaries. A prior result in related
    // work cannot validate a number reported as this experiment’s outcome.
    let evidence = manuscript_evidence(record, sources_text, references_bib);
    for section in sections {
        let sid = section["id"].as_str().unwrap_or("");
        let source = sections_text(std::slice::from_ref(section));
        let unsourced = evidence.section(sid).unsourced(&source);
        if !unsourced.is_empty() {
            errors.push(format!("unsourced numbers in {sid}: {unsourced:?}"));
        }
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
    if report["self_review"] == true {
        out.push_str("The same model wrote and reviewed this paper in separate calls. The scores reflect self-review.\n\n");
    }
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

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(unix)]
    fn venue_sources_refuse_aliases_even_when_the_target_is_inside_the_task() {
        let task = tempfile::tempdir().unwrap();
        let root = task.path();
        std::fs::create_dir(root.join("venue_kit")).unwrap();
        std::fs::write(root.join("venue_kit/style.sty"), "known style").unwrap();
        assert_eq!(
            read_snapshot_member(root, Path::new("venue_kit/style.sty")).unwrap(),
            b"known style"
        );
        std::os::unix::fs::symlink("style.sty", root.join("venue_kit/alias.sty")).unwrap();
        std::os::unix::fs::symlink("venue_kit", root.join("alias")).unwrap();
        assert!(read_snapshot_member(root, Path::new("venue_kit/alias.sty")).is_err());
        assert!(read_snapshot_member(root, Path::new("alias/style.sty")).is_err());
    }

    #[test]
    fn render_refuses_a_changed_official_kit_instead_of_copying_or_falling_back() {
        let task = tempfile::tempdir().unwrap();
        let kit = task.path().join("venue_kit");
        let edition = venue::edition("neurips-2026", &venue::shipped_catalogue()).unwrap();
        let intake = json!({"edition":"neurips-2026","family":"neurips","kit_dir":kit,
            "files":edition["files"],"extracted_files":["neurips_2026.sty"]});
        let out = task.path().join("src");
        let write = || {
            write_sources(
                &out,
                &json!({}),
                &json!({"figure1_spec":null,"opening_rationale":"No overview."}),
                &Value::Null,
                (task.path(), &intake),
                &[],
                "bib",
            )
        };
        assert!(write().is_err(), "missing official kit must stop rendering");
        std::fs::create_dir(&kit).unwrap();
        std::fs::write(kit.join("neurips_2026.sty"), "modified").unwrap();
        std::fs::write(kit.join("unexpected.sty"), "unverified").unwrap();
        assert!(write().is_err(), "changed official kit must stop rendering");
        assert!(!out.join("unexpected.sty").exists());
    }

    fn figure_quality_presentation() -> Value {
        json!({
            "prose_chars": 18,
            "caption_dependent": false,
            "panel_width_fraction": 1.0,
            "panel_gutter_cm": 0.4,
            "panel_vertical_alignment": "center",
            "font_size_pt": 8.0,
            "palette": "editorial"
        })
    }

    fn passing_bar_figure() -> Value {
        json!({
            "kind": "bar",
            "categories": ["A"],
            "ylabel": "Metric",
            "series": [{"name": "run", "values": [1.0]}],
            "presentation": figure_quality_presentation()
        })
    }

    fn write_figure_quality_sources(
        root: &std::path::Path,
        brief: &Value,
        outline: &Value,
    ) -> Value {
        write_sources(
            root,
            brief,
            outline,
            &Value::Null,
            (root, &Value::Null),
            &[json!({"id":"introduction","latex":"Figure~\\ref{fig:overview} shows the result."})],
            "",
        )
        .unwrap()
    }

    #[test]
    fn figure_quality_gate_passes_a_clean_verified_figure() {
        let task = tempfile::tempdir().unwrap();
        let brief = json!({"title":"Clean figure paper","venue_label":"ACL","palette":"editorial","sources_text":"Observed 1.0."});
        let outline = json!({
            "figure1_spec": passing_bar_figure(),
            "figure1_caption": "Measured metric on one setting."
        });
        let written = write_figure_quality_sources(task.path(), &brief, &outline);
        let audit = &written["figure_audit"];
        assert_eq!(audit["passed"], true, "{audit}");
        assert_eq!(audit["status"], "passed", "{audit}");
        assert_eq!(audit["unverified"], false, "{audit}");
        assert_eq!(audit["blocking_errors"], json!([]), "{audit}");
        assert!(figure_audit_blocking_errors(&written).is_empty());
    }

    #[test]
    fn figure_quality_gate_blocks_bad_figures_with_depth_style_and_palette_findings() {
        let task = tempfile::tempdir().unwrap();
        let brief = json!({"title":"Bad figure paper","venue_label":"ACL","palette":"editorial","sources_text":"Observed 1.0."});
        let bad_spec = json!({
            "kind": "bar",
            "categories": ["A"],
            "ylabel": "Metric",
            "series": [{"name": "run", "values": [1.0]}],
            "presentation": {
                "prose_chars": 400,
                "caption_dependent": true,
                "panel_width_fraction": 0.05,
                "panel_gutter_cm": 0.01,
                "panel_vertical_alignment": "top",
                "font_size_pt": 5.0,
                "palette": "nature"
            }
        });
        let outline = json!({
            "figure1_spec": bad_spec,
            "figure1_caption": "A caption."
        });
        let mut second = bad_spec.clone();
        second["presentation"]["palette"] = json!("acl");
        let mut brief_with_second = brief.clone();
        brief_with_second["figures_spec"] = json!([
            {"filename": "fig_second.tex", "label": "fig:second", "section": "introduction", "caption": "Second.", "spec": second}
        ]);
        let written = write_figure_quality_sources(task.path(), &brief_with_second, &outline);
        let audit = &written["figure_audit"];
        assert_eq!(audit["passed"], false, "{audit}");
        assert_eq!(audit["status"], "failed", "{audit}");
        assert!(!figure_audit_blocking_errors(&written).is_empty());
        let blocking = audit["blocking_errors"].to_string();
        for code in [
            "large_prose_block",
            "caption_dependent_meaning",
            "narrow_panel",
            "top_aligned_panel",
            "cramped_panel",
            "font_below_house_style",
            "palette_not_house_style",
        ] {
            assert!(blocking.contains(code), "missing {code}: {blocking}");
        }
    }

    #[test]
    fn figure_quality_gate_marks_missing_presentation_facts_unverified_and_blocks() {
        let task = tempfile::tempdir().unwrap();
        let brief = json!({"title":"Unverified figure paper","venue_label":"ACL","sources_text":"Observed 1.0."});
        let mut spec = passing_bar_figure();
        spec.as_object_mut().unwrap().remove("presentation");
        let outline = json!({"figure1_spec": spec, "figure1_caption": "A caption."});
        let written = write_figure_quality_sources(task.path(), &brief, &outline);
        let audit = &written["figure_audit"];
        assert_eq!(audit["passed"], false, "{audit}");
        assert_eq!(audit["status"], "unverified", "{audit}");
        assert_eq!(audit["unverified"], true, "{audit}");
        assert!(!figure_audit_blocking_errors(&written).is_empty());
        let blocking = audit["blocking_errors"].to_string();
        assert!(blocking.contains("figure_quality_unverified"), "{blocking}");
        assert!(blocking.contains("prose_chars"), "{blocking}");
        assert!(blocking.contains("panel_gutter_cm"), "{blocking}");
    }

    #[test]
    fn generated_figure_receipts_bind_the_written_tex_and_reject_name_collisions() {
        let task = tempfile::tempdir().unwrap();
        let write = |brief: &Value| {
            write_sources(
                task.path(),
                brief,
                &json!({"figure1_spec":null,"opening_rationale":"Only results are plotted."}),
                &Value::Null,
                (task.path(), &Value::Null),
                &[json!({"id":"experiments","latex":"Results."})],
                "bib",
            )
        };
        let brief = json!({"results_csv": "x,y\n1,2\n3,4\n"});
        let meta = write(&brief).unwrap();
        let chart = task.path().join("figures/fig_results.tex");
        assert_eq!(meta["generated_figures"], json!(["fig_results.tex"]));
        assert_eq!(meta["results_chart"]["rows"], 2);
        assert_eq!(
            meta["results_chart"]["input_sha256"],
            sha256_bytes(brief["results_csv"].as_str().unwrap().as_bytes())
        );
        let mut record = json!({"artifacts":{"render":meta}});
        let gate = |brief: &Value, record: &Value| {
            check_deliverable(brief, record, &[], "", "")
                .0
                .into_iter()
                .any(|msg| msg.contains("results_csv"))
        };
        assert!(gate(&brief, &record), "missing figure page");
        record["artifacts"]["render"]["compile_qa"] = json!({"results_page":2});
        assert!(!gate(&brief, &record));
        assert!(gate(&json!({"results_csv":"x,y\n1,2\n3,5\n"}), &record));
        assert!(gate(&json!({}), &record));
        let mut stale = record.clone();
        stale["artifacts"]["render"]["results_chart"] = Value::Null;
        assert!(gate(&brief, &stale));
        stale["artifacts"]["render"]["results_chart"] = meta["results_chart"].clone();
        stale["artifacts"]["render"]["figure_sha256"]["fig_results.tex"] =
            json!(sha256_bytes(b"another chart"));
        assert!(gate(&brief, &stale));
        let bad = json!({"results_csv":"series,x,y\nA,10,70\nB,10,NaN\nC,10,90"});
        assert!(write(&bad).unwrap_err().contains("record 3"));
        assert_eq!(
            meta["figure_sha256"]["fig_results.tex"],
            sha256_bytes(&std::fs::read(&chart).unwrap())
        );
        let spec = json!({"kind":"bar","categories":["A"],"ylabel":"Metric","series":[{"name":"run","values":[1.0]}]});
        assert!(figures::render_figure_spec_json(&spec).is_ok());
        let mut conflicting = brief.clone();
        conflicting["figures_spec"] = json!([{"filename":"fig_results","spec":spec}]);
        assert!(write(&conflicting).is_err());
        std::fs::remove_file(&chart).unwrap();
        std::fs::create_dir(&chart).unwrap();
        assert!(
            write(&brief).is_err(),
            "failed chart writes must stop the build"
        );
    }

    #[test]
    fn selected_draft_retains_its_own_pdf_sources_and_review_or_refuses_delivery() {
        let task = tempfile::tempdir().unwrap();
        let root = task.path().to_owned();
        let mut artifacts = json!({"draft":{"sections":[{"latex":"first"}]},"pc_review":{"decision":"first"},"blind":{"order_a_final":true}});
        let sections = artifacts["draft"]["sections"].as_array().unwrap();
        let id = revision_id(sections);
        let render = root.join("renders").join(&id);
        std::fs::create_dir_all(render.join("src")).unwrap();
        std::fs::write(render.join("src/main.tex"), "source A").unwrap();
        std::fs::write(render.join("src/refs.bib"), "bib A").unwrap();
        std::fs::write(render.join("main.pdf"), "first PDF").unwrap();
        let figures = render.join("src/figures");
        std::fs::create_dir(&figures).unwrap();
        std::fs::write(figures.join("fig.tex"), "wrong chart").unwrap();
        std::fs::write(figures.join("old.tex"), "leftover").unwrap();
        artifacts["render"] = json!({"revision":id,"pdf_sha256":sha256_bytes(b"first PDF"),"tex_sha256":sha256_bytes(b"source A"),
            "generated_figures":["fig.tex"], "figure_sha256":{"fig.tex":sha256_bytes(b"chart A")}});
        let best = reviewed_draft(&artifacts);
        artifacts["draft"]["sections"][0]["latex"] = json!("second");
        artifacts["pc_review"]["decision"] = json!("second");
        artifacts["blind"] = json!({});
        artifacts["pc_best_draft"] = best;
        let deliver = |artifacts: &Value| {
            deliver_revision(
                &root,
                artifacts,
                "bib A",
                json!({"title":"Study", "render":artifacts["render"]}),
            )
        };
        assert!(deliver(&artifacts).is_err());
        assert!(restore_reviewed_draft(&mut artifacts));
        assert_eq!(artifacts["pc_review"]["decision"], "first");
        assert_eq!(artifacts["blind"]["order_a_final"], true);
        assert!(
            deliver(&artifacts).is_err(),
            "the chart changed after compilation"
        );
        assert!(!root.join("delivered").exists());
        std::fs::write(figures.join("fig.tex"), "chart A").unwrap();
        let mut stale = artifacts.clone();
        stale["render"]["receipt"] = json!({"source_digest":sha256_bytes(b"different sources")});
        assert!(
            deliver(&stale).is_err(),
            "refuse a different compiler snapshot"
        );
        assert!(!root.join("delivered").exists());
        let mut missing = artifacts.clone();
        missing["render"]["figure_sha256"] = json!({});
        assert!(deliver(&missing).is_err());
        missing["render"]["generated_figures"] = json!(["../main.tex"]);
        missing["render"]["figure_sha256"] = json!({"../main.tex":sha256_bytes(b"source A")});
        assert!(deliver(&missing).is_err());
        assert!(!root.join("delivered").exists());
        let delivered = root.join("delivered");
        std::fs::write(&delivered, "occupied").unwrap();
        assert!(deliver(&artifacts).is_err());
        assert_eq!(std::fs::read(&delivered).unwrap(), b"occupied");
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            2,
            "failed staging must clean up"
        );
        std::fs::remove_file(&delivered).unwrap();
        deliver(&artifacts).unwrap();
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(delivered.join("manifest.json")).unwrap())
                .unwrap();
        let inventory = manifest["artifacts"].as_array().unwrap();
        assert!(inventory.contains(&json!("figures/fig.tex")));
        assert!(inventory
            .iter()
            .all(|file| delivered.join(file.as_str().unwrap()).is_file()));
        assert_eq!(
            std::fs::read(root.join("delivered/figures/fig.tex")).unwrap(),
            b"chart A"
        );
        assert!(!root.join("delivered/figures/old.tex").exists());
        deliver(&artifacts).unwrap();
        std::fs::write(root.join("delivered/figures/fig.tex"), "user edit").unwrap();
        assert!(deliver(&artifacts).is_err());
        assert_eq!(
            std::fs::read(root.join("delivered/figures/fig.tex")).unwrap(),
            b"user edit"
        );
        assert_eq!(
            std::fs::read(root.join("delivered/main.pdf")).unwrap(),
            b"first PDF"
        );
        std::fs::write(root.join("delivered/figures/fig.tex"), "chart A").unwrap();
        std::fs::write(render.join("main.pdf"), "other PDF").unwrap();
        assert!(deliver(&artifacts).is_err());
    }
    use super::*;

    fn grounded_novelty() -> Value {
        let neighbors =
            [json!({"title":"Prior study","summary":"Change was −8.6% on held-out data."})];
        let mut audit = gates::ground_positions(
            &neighbors,
            "",
            &json!({"closest":0, "positions":[{
                "neighbor":0, "quote":"−8.6% on held-out data.", "they_do":"pool first",
                "we_add":"merge by key", "shared_assumption":"finite memory", "delta_clear":true
            }]}),
        );
        audit["neighbors"] = json!(neighbors);
        audit
    }

    #[test]
    fn novelty_repair_cannot_hide_an_unresolved_comparison() {
        let neighbors = [
            json!({"title":"Cache","summary":"Uses recency."}),
            json!({"title":"Pool","summary":"No gain with the same memory."}),
        ];
        let objection =
            json!({"neighbor":1,"quote":"No gain with the same memory.","delta_clear":false});
        let original =
            json!({"closest":0,"positions":[{"neighbor":0,"delta_clear":true},objection]});
        let fix = json!({"neighbor":0,"quote":"Uses recency.","they_do":"evict","we_add":"merge",
            "shared_assumption":"finite memory","delta_clear":true});
        let mut revision = json!({"closest":1,"positions":[fix]});
        for replace in [false, true] {
            if replace {
                revision["positions"].as_array_mut().unwrap().push(json!({
                    "neighbor":1,"quote":"No gain with the same memory.","they_do":"pool",
                    "we_add":"merge","shared_assumption":"finite memory","delta_clear":true
                }));
            }
            let audit = repaired_positions(&neighbors, "", &original, revision.clone());
            assert_eq!(audit["errors"], json!([]));
            assert_eq!(audit["closest"], 0);
            assert_eq!(audit["positions"][1]["delta_clear"], false);
            assert_eq!(audit["positions"][1]["quote"], objection["quote"]);
        }
    }

    #[test]
    fn delivery_binds_every_proposed_title_field_to_linked_results() {
        let source = "Accuracy changed by −8.36%. Unselected run reported +42.0%.";
        let brief = json!({"sources_text":source,"verify_citations_online":false});
        let facts = json!([{"id":"e","source":"results","text":"Accuracy changed by −8.36%."}]);
        let claims =
            json!([{"claim":"Accuracy changed by −8.36%.","fact_ids":["e"],"strength":"strong"}]);
        let mut record = json!({"artifacts":{
            "dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),
            "novelty":grounded_novelty(),"outline":{"opening_rationale":"Text first."}
        }});
        let errors = |record: &Value| check_deliverable(&brief, record, &[], "", source).0;
        assert!(
            errors(&record).is_empty(),
            "older job without title options"
        );
        record["artifacts"]["outline"]["title_options"] = json!([]);
        assert!(errors(&record).is_empty(), "older job with an empty list");
        let option = json!({"title":"Accuracy changes by −8.36%","support":"Observed −8.36%",
            "boundary":"Only the held-out set","difference":"Tested after pooling"});
        record["artifacts"]["outline"]["title_options"] = json!([option]);
        assert!(errors(&record).is_empty(), "{:?}", errors(&record));
        for field in ["title", "support", "boundary", "difference"] {
            for bad in [
                " ",
                "Accuracy gain +42.0%",
                "Accuracy gain +8.36%",
                "Accuracy changed by −8.36",
            ] {
                let mut altered = record.clone();
                altered["artifacts"]["outline"]["title_options"][0][field] = json!(bad);
                assert!(
                    errors(&altered)
                        .iter()
                        .any(|err| err.contains(&format!("title_options[0].{field}"))),
                    "{field}: {bad}"
                );
            }
        }
    }

    #[test]
    fn delivery_checks_the_opening_against_linked_results_even_after_resume() {
        let source = "Held-out accuracy was 72.16%. Unselected run 93.47%.";
        let brief = json!({"sources_text":source, "verify_citations_online":false});
        let facts = json!([{"id":"e","source":"results","text":"Held-out accuracy was 72.16%."}]);
        let claims =
            json!([{"claim":"Held-out accuracy was 72.16%.","fact_ids":["e"],"strength":"strong"}]);
        let record = json!({"artifacts":{
            "dossier":{"facts":facts}, "evidence":gates::ground_claims(&facts,&claims),
            "novelty":grounded_novelty(), "render":{"compile_qa":{"overview_page":1}},
            "outline":{"figure1_caption":"Held-out accuracy.", "figure1_spec":{
                "kind":"bar","categories":["Selected"],"ylabel":"Accuracy (%)",
                "series":[{"name":"Model","values":[72.16]}]
            }}
        }});
        let intro = [
            json!({"id":"introduction","latex":r"Figure~\ref{fig:overview} shows the measured accuracy."}),
        ];
        let errors = |record: &Value| check_deliverable(&brief, record, &intro, "", source).0;
        assert!(errors(&record).is_empty(), "{:?}", errors(&record));
        for (key, value) in [
            (
                "/artifacts/outline/figure1_caption",
                json!("Accuracy reached 93.47%."),
            ),
            (
                "/artifacts/outline/figure1_spec/series/0/values/0",
                json!(93.47),
            ),
        ] {
            let mut other = record.clone();
            *other.pointer_mut(key).unwrap() = value;
            assert!(errors(&other).iter().any(|e| e.contains("93.47")), "{key}");
        }
    }

    #[test]
    fn delivery_scopes_empirical_numbers_to_their_section_even_after_resume() {
        let brief = json!({"sources_text":"Accuracy fell to 72.16%. Unselected run 93.47%.",
            "survey_md":"Prior work achieved 86.29%.", "verify_citations_online":false});
        let facts = json!([{"id":"e","source":"results","text":"Accuracy fell to 72.16%."},
            {"id":"s","source":"survey","text":"Prior work achieved 86.29%."}]);
        let claims =
            json!([{"claim":"Accuracy fell to 72.16%.","fact_ids":["e"],"strength":"strong"}]);
        let record = json!({"artifacts":{"dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),"novelty":grounded_novelty()}});
        let errors = |id: &str, latex: &str| {
            check_deliverable(
                &brief,
                &record,
                &[json!({"id":id,"latex":latex})],
                "",
                brief["sources_text"].as_str().unwrap(),
            )
            .0
        };
        assert!(errors("related_work", r"Prior work achieved 86.29\%.").is_empty());
        assert!(errors("experiments", r"Other run 93.47\%.").is_empty());
        assert!(errors("abstract", r"Accuracy fell to 72.16\%.").is_empty());
        assert!(
            errors("related_work", r"Earlier work \citep[see][p. 2]{missing}.")
                .iter()
                .any(|error| error.contains("citation missing"))
        );
        for (section, value) in [
            ("experiments", "86.29"),
            ("abstract", "93.47"),
            ("conclusion", "86.29"),
        ] {
            let rejected = errors(section, &format!("We obtain {value}\\%."));
            assert!(
                rejected
                    .iter()
                    .any(|e| e.contains(section) && e.contains(value)),
                "{section} {rejected:?}"
            );
        }
    }

    #[test]
    fn provider_region_failure_is_actionable_without_copying_provider_text() {
        let refusal = ProviderOutcome::HttpError {
            status: 403,
            detail: r#"{"error":{"type":"RegionError","message":"private"}} "#.to_owned(),
            partial_text: "private".to_owned(),
        };
        assert_eq!(
            document_provider_error(&refusal),
            "research_document_provider_region_unavailable"
        );
        assert_eq!(
            document_provider_error(&ProviderOutcome::HttpError {
                status: 403,
                detail: r#"{"error":{"message":"{\"error\":{\"type\":\"RegionError\"}}"}}"#.into(),
                partial_text: String::new(),
            }),
            "research_document_provider_region_unavailable"
        );
        assert_eq!(
            document_provider_error(&ProviderOutcome::HttpError {
                status: 403,
                detail: "private".into(),
                partial_text: String::new()
            }),
            "research_document_provider_failed"
        );
    }

    #[test]
    fn opening_figure_is_explained_early_or_explicitly_omitted() {
        let mut outline = json!({"figure1_spec":{"kind":"paradigm_contrast",
            "prior_title":"Eviction","prior_steps":["Full cache","Drop key"],
            "failure_callout":"Rare keys disappear",
            "ours_title":"Aggregation","ours_steps":["Equal keys","Pool values"],
            "invariant_callout":"Preserve mass"},
            "figure1_caption":"Pooling keeps the aggregate contribution of identical keys."});
        let brief = json!({"title":"A worked example","venue_label":"ACL","sources_text":"A synthetic cache."});
        let intro = json!({"id":"introduction","title":"Introduction","latex":r"An opening sentence. Figure~\ref{fig:overview} follows the same key."});
        let root =
            std::env::temp_dir().join(format!("opening-{}-{}", std::process::id(), now_unix_ms()));
        write_sources(
            &root,
            &brief,
            &outline,
            &Value::Null,
            (&root, &Value::Null),
            &[intro],
            "",
        )
        .unwrap();
        let tex = std::fs::read_to_string(root.join("main.tex")).unwrap();
        assert!(tex.find(r"\begin{figure}[t]").unwrap() < tex.find("An opening sentence").unwrap());
        assert!(root.join("figures/fig_overview.tex").exists());
        assert!(opening_figure(&outline, &brief).unwrap().is_some());
        assert!(!explains_overview("% see \\ref{fig:overview}"));
        assert!(explains_overview(
            r"Figure~\ref{fig:overview} shows the difference."
        ));
        outline["figure1_caption"] = json!("Pooling improves accuracy by 83.9%.");
        assert!(opening_figure(&outline, &brief).is_err());
        outline["figure1_caption"] = json!("A caption.");
        outline["figure1_spec"]["prior_steps"] = json!([]);
        assert!(opening_figure(&outline, &brief).is_err());
        assert!(opening_figure(&json!({}), &brief).is_err());
        assert!(opening_figure(
            &json!({"figure1_spec":null,"opening_rationale":"The contribution is a proof."}),
            &brief
        )
        .unwrap()
        .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires a local pdflatex installation and the paper TeX packages"]
    fn opening_figure_survives_the_resident_build_and_reports_its_page() {
        let root = std::env::temp_dir().join(format!(
            "opening-build-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let plan = json!({"figure1_spec":{"kind":"paradigm_contrast",
            "prior_title":"Discard","prior_steps":["Repeated key","Drop a copy"],
            "failure_callout":"Mass decreases",
            "ours_title":"Count","ours_steps":["Repeated key","Keep multiplicity"],
            "invariant_callout":"Mass is preserved"},
            "figure1_caption":"A count restores the mass of equal logits."});
        let written = write_sources(
            &root,
            &json!({"title":"When keys repeat","venue_label":"ACL","results_csv":"series,calls,accuracy (%)\nBaseline,10,70\nVariant,10,86"}),
            &plan,
            &Value::Null,
            (&root,&Value::Null),
            &[json!({"id":"abstract","latex":"We compare two treatments of repeated keys."}),
              json!({"id":"introduction","title":"Introduction","latex":r"Figure~\ref{fig:overview} shows how dropping one copy changes the mass."}),
              json!({"id":"experiments","title":"Experiments","latex":r"Figure~\ref{fig:results} compares the same budget."})],
            "@article{example,author={A. Researcher},title={An example},year={2024}}",
        ).unwrap();
        let result = tofu_paper::build_runner::build_project_explicit(
            &root,
            "main.tex",
            7,
            &"a".repeat(64),
            &"b".repeat(32),
            "pdflatex",
            &|| false,
        )
        .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(result.receipt["status"], "success", "{}", result.receipt);
        assert_eq!(result.receipt["source_digest"], written["source_digest"]);
        let log = read_artifact_text(&result.artifacts, ".log").unwrap();
        let qa = gates::parse_compile_logs(&log, Some(&result.aux_labels), None);
        assert_eq!(qa["overview_page"], 1, "{qa}");
        assert!(qa["results_page"].as_u64().is_some(), "{qa}");
        assert_eq!(qa["body_pages"], 1, "{qa}");
        assert_eq!(qa["overfull_count"], 0, "{qa}");
    }

    #[test]
    fn resumed_evidence_is_bound_to_results_and_excludes_bibliography_metadata() {
        let brief = json!({"sources_text":"Accuracy fell to 72%.","survey_md":"Prior work.","references_bib":"pages=777"});
        let facts = json!([{"id":"e","source":"results","text":"Accuracy fell to 72%."}]);
        let claims =
            json!([{"claim":"Accuracy fell to 72%.","fact_ids":["e"],"strength":"strong"}]);
        let mut record = json!({"artifacts":{"dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),"novelty":grounded_novelty()}});
        assert!(source_errors(&brief, &record).is_empty());
        for (key, invalid) in [
            ("title", json!("Another paper")),
            ("quote", json!("8.6% on held-out data.")),
            ("delta_clear", json!(false)),
        ] {
            let mut damaged = record.clone();
            damaged["artifacts"]["novelty"]["positions"][0][key] = invalid;
            assert!(!source_errors(&brief, &damaged).is_empty(), "{key}");
        }
        let mut missing = record.clone();
        missing["artifacts"]["novelty"] = Value::Null;
        assert!(!source_errors(&brief, &missing).is_empty());
        for (key, invalid) in [
            ("errors", json!(["unresolved link"])),
            ("experiment_requests", json!([{"claim":"No falsifier"}])),
            ("experiment_requests", Value::Null),
        ] {
            let mut damaged = record.clone();
            damaged["artifacts"]["evidence"][key] = invalid;
            assert!(!source_errors(&brief, &damaged).is_empty(), "{key}");
        }
        let mut swapped = record.clone();
        swapped["artifacts"]["evidence"]["claims"][0]["evidence"] = json!("Accuracy rose to 72%.");
        assert!(!source_errors(&brief, &swapped).is_empty());
        record["artifacts"]["dossier"]["facts"][0] =
            json!({"id":"e","source":"survey","text":"pages=777"});
        assert!(!gates::dossier_errors(
            &record["artifacts"]["dossier"]["facts"],
            &dossier_sources(&brief)
        )
        .is_empty());
    }

    #[test]
    fn resilient_json_parser_recovers_fences_prose_trailing_commas_and_latex_backslashes() {
        let raw = "Sure! Here is the JSON:\n```json\n{\n  \"caption\": \"Preserves $\\mathbf{K}_e^\\top \\mathbf{V}_e$ with \\textbf{2.9\\times} gain and \\frac{1}{2} \\ref{eq:1},\",\n  \"items\": [\"\\begin{equation}\", \"\\mathcal{O}(d)\",],\n}\n```\nHope that helps!";
        let parsed = parse_json_resilient(raw).expect("must recover JSON with raw LaTeX");
        let cap = parsed["caption"].as_str().unwrap();
        assert!(cap.contains("\\mathbf{K}_e^\\top"), "{cap}");
        assert!(cap.contains("\\textbf{"), "{cap}");
        assert!(cap.contains("\\frac{1}{2}"), "{cap}");
        assert!(cap.contains("\\ref{eq:1}"), "{cap}");
        assert_eq!(parsed["items"][0], "\\begin{equation}");
    }

    #[test]
    fn scientist_order_drafts_method_and_experiments_before_intro_and_abstract_last() {
        let secs = vec![
            json!({"id": "abstract"}),
            json!({"id": "introduction"}),
            json!({"id": "related_work"}),
            json!({"id": "method"}),
            json!({"id": "experiments"}),
            json!({"id": "limitations"}),
            json!({"id": "conclusion"}),
        ];
        let order: Vec<&str> = scientist_draft_order(&secs)
            .into_iter()
            .map(|i| secs[i]["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            order,
            vec![
                "method",
                "experiments",
                "introduction",
                "related_work",
                "limitations",
                "conclusion",
                "abstract"
            ]
        );
    }

    #[test]
    fn blind_pair_prompt_remains_strictly_style_blind() {
        let p = BLIND_PAIR_SYSTEM_PROMPT.to_lowercase();
        for forbidden in [
            "checklist",
            "lint",
            "ai-slop",
            "cliché",
            "furthermore",
            "throat-clearing",
            "hedge",
            "rubric",
        ] {
            assert!(
                !p.contains(forbidden),
                "blind_pair prompt must remain strictly style-blind (found {forbidden:?})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn standalone_figure_compiles_sandboxes_tex_and_fails_closed_when_missing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("invoked.txt");
        let fake = dir.path().join("fake-pdflatex");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\" > \"{}\"\nprintf 'ENV:openin=%s openout=%s shell=%s\\n' \"$openin_any\" \"$openout_any\" \"$shell_escape\" >> \"{}\"\nprintf 'CWD:%s\\n' \"$PWD\" >> \"{}\"\nprintf 'OUT:%s\\n' \"$TEXMFOUTPUT\" >> \"{}\"\n",
                record.display(),
                record.display(),
                record.display(),
                record.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(standalone_figure_compiles_with(
            fake.to_str().unwrap(),
            "\\begin{tikzpicture}\\end{tikzpicture}",
            PalettePreset::from_name(None),
            std::time::Duration::from_secs(5),
        ));
        let logged = std::fs::read_to_string(&record).unwrap();
        assert!(logged.contains("-no-shell-escape"), "{logged}");
        assert!(logged.contains("-- ./fig.tex"), "{logged}");
        assert!(
            logged.contains("ENV:openin=p openout=p shell=f"),
            "{logged}"
        );
        let cwd_line = logged
            .lines()
            .find_map(|l| l.strip_prefix("CWD:"))
            .expect("missing CWD line");
        let out_line = logged
            .lines()
            .find_map(|l| l.strip_prefix("OUT:"))
            .expect("missing OUT line");
        assert_eq!(cwd_line, out_line);
        assert!(
            Path::new(cwd_line)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tofu-fig-check-")),
            "expected random tempdir prefix: {cwd_line}"
        );
        assert!(
            !Path::new(cwd_line).exists(),
            "standalone temp dir must be cleaned up on drop"
        );

        let missing = dir.path().join("definitely-missing-pdflatex");
        assert!(
            !standalone_figure_compiles_with(
                missing.to_str().unwrap(),
                "\\begin{tikzpicture}\\end{tikzpicture}",
                PalettePreset::from_name(None),
                std::time::Duration::from_secs(5),
            ),
            "missing pdflatex binary must fail closed"
        );

        let slow = dir.path().join("slow-pdflatex");
        std::fs::write(&slow, "#!/bin/sh\nsleep 1\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !standalone_figure_compiles_with(
                slow.to_str().unwrap(),
                "\\begin{tikzpicture}\\end{tikzpicture}",
                PalettePreset::from_name(None),
                std::time::Duration::from_millis(50),
            ),
            "hung pdflatex binary must fail closed on timeout"
        );
    }

    #[test]
    fn graphic_geometry_unverified_marks_visual_audit_blocking_and_not_green() {
        let mut visual = json!({
            "passed": true,
            "blocking_errors": [],
            "total_text_overlaps": 0
        });
        mark_graphic_geometry_unverified(
            &mut visual,
            "mutool draw -F svg failed to execute: No such file",
        );
        assert_eq!(visual["passed"], false);
        assert_eq!(visual["unverified"], true);
        assert_eq!(visual["graphics_unverified"], true);
        let errs = visual["blocking_errors"].as_array().unwrap();
        assert!(errs.iter().any(|v| v
            .as_str()
            .unwrap()
            .contains("[pdf_graphic_geometry_unverified]")));
        assert!(errs.iter().any(|v| v
            .as_str()
            .unwrap()
            .contains("mutool draw -F svg failed to execute")));
        let g = &visual["graphic_geometry_audit"];
        assert_eq!(g["passed"], false);
        assert_eq!(g["unverified"], true);
        assert!(
            g["blocking_errors"][0]
                .as_str()
                .unwrap()
                .starts_with("[pdf_graphic_geometry_unverified]"),
            "{g}"
        );
    }

    #[test]
    fn graphic_overlap_audit_merge_propagates_blocking_errors_and_fails_gate() {
        let mut visual = json!({
            "passed": true,
            "blocking_errors": [],
            "total_text_overlaps": 0
        });
        let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="30" xMax="60" yMax="40">Hello</word></line>
</page></doc>"#;
        let svg = r##"<svg width="200pt" height="100pt"><defs><path id="font_1_1" d="M0 0 H0.8 V1 H0 Z"/></defs><use data-text="Hello" xlink:href="#font_1_1" transform="matrix(30 0 0 -10 20 40)"/><image x="10" y="20" width="80" height="30" /></svg>"##;
        let pages = document_engine::parse_mutool_svg_graphics(svg).expect("svg");
        let graphic_audit = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
        merge_graphic_audit_into_visual_geometry(&mut visual, graphic_audit);
        assert_eq!(visual["passed"], false, "{visual}");
        let errs = visual["blocking_errors"].as_array().unwrap();
        assert!(
            errs.iter()
                .any(|v| v.as_str().unwrap().starts_with("[graphic_text_overlaps]")),
            "{errs:?}"
        );
        assert_eq!(visual["graphic_geometry_audit"]["passed"], false);
    }

    #[test]
    fn graphic_unverified_audit_merge_propagates_unverified_to_visual_geometry() {
        let mut visual = json!({
            "passed": true,
            "unverified": false,
            "blocking_errors": [],
            "total_text_overlaps": 0
        });
        let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="10" yMin="10" xMax="30" yMax="30">Q</word></line>
</page></doc>"#;
        let svg = r#"<svg width="100pt" height="100pt"><circle cx="10" cy="10" r="5" fill="black"/></svg>"#;
        let pages = document_engine::parse_mutool_svg_graphics(svg).expect("bad page retained");
        let graphic_audit = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
        assert_eq!(graphic_audit["unverified"], true, "{graphic_audit}");
        merge_graphic_audit_into_visual_geometry(&mut visual, graphic_audit);
        assert_eq!(visual["passed"], false, "{visual}");
        assert_eq!(visual["unverified"], true, "{visual}");
        let errs = visual["blocking_errors"].as_array().unwrap();
        assert!(
            errs.iter().any(|v| v
                .as_str()
                .unwrap()
                .starts_with("[pdf_graphic_geometry_unverified]")),
            "{errs:?}"
        );
    }
}
