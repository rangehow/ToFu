//! Shared Multi-Model Vision Runtime, Single-Pass Visual Candidate Renderer,
//! Region-Scoped Synthesis Patcher, and Dual-Channel Visual Jury Runner.
//!
//! Single authority in `tofu-core-rs` shared by both:
//! - Academic Paper Figure Workshop (`paper_figure_workshop.rs`)
//! - Slide Deck Visual Workshop & Visual QA (`slides_workshop.rs`)
//!
//! Eliminates duplicated model-routing pool discovery, failover loops, vision
//! placeholder filtering, single-pass Chromium candidate QA, and region-scoped
//! refinement handling across both visual pipelines.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tofu_paper::document_engine;
use tofu_research::research::figure_render::{
    self, DomLayoutAudit, FigureInput, FigureRenderRequest,
};
use tofu_research::research::figure_studio;
use tofu_research::research::figures::PalettePreset;
use tofu_visual::grounding::audit_numeric_grounding;
use tofu_visual::jury::{
    evaluate_visual_consensus, VisualConsensus, VisualJudgeVerdict, VisualJuryPolicy,
};
use tofu_visual::region_patch::{apply_region_patches, extract_regions, RegionPatch};
use tofu_visual::scene::VisualScene;

use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::types::MessageImage;

use super::paper_panel::{
    build_resolver, call_local_cli_model_json, call_resolved_model_json,
    discover_local_cli_panel_candidates, filter_vision_capable_candidates,
    is_missing_image_placeholder, model_is_excluded, parse_string_vec, LocalCliCandidate,
    PaperPanelContext,
};
use super::paper_studio::{
    audit_figure_preview_png, inspect_pdf_raster_coverage, render_single_pdf_png,
    run_mutool_graphic_audit, run_pdftotext_bbox,
};

pub(crate) const VISUAL_JURY_MAX_TOKENS: u64 = 8_192;

/// One candidate returned from single-pass Chromium CDP render + deterministic QA +
/// numeric grounding verification.
pub(crate) struct HtmlCandidateOutcome {
    pub pdf_path: PathBuf,
    pub png_path: Option<PathBuf>,
    pub det_ok: bool,
    pub issues: Vec<String>,
    pub visual_geom: Value,
    pub graphic_audit: Option<Value>,
    pub pixel_audit: Value,
    pub bbox_xml: Option<String>,
    pub dom_audit: Option<DomLayoutAudit>,
    pub vector_scene: Option<VisualScene>,
}

/// Resolve diverse vision-capable HTTP and local_cli model candidates for
/// autonomous visual authoring and independent multi-model jury evaluation.
pub(super) fn discover_vision_pool(
    ctx: &PaperPanelContext<'_>,
    requested_models: &[String],
    limit: usize,
) -> (
    Vec<(String, String, Vec<ResolvedProviderRoute>)>,
    Vec<LocalCliCandidate>,
) {
    discover_vision_pool_filtered(ctx, requested_models, &HashSet::new(), limit)
}

/// Exclusion-aware variant of [`discover_vision_pool`] honoring explicit
/// `exclude_models` across both HTTP OAuth/API routes and `local_cli` routes.
pub(super) fn discover_vision_pool_filtered(
    ctx: &PaperPanelContext<'_>,
    requested_models: &[String],
    excluded_models: &HashSet<String>,
    limit: usize,
) -> (
    Vec<(String, String, Vec<ResolvedProviderRoute>)>,
    Vec<LocalCliCandidate>,
) {
    let mut http = build_resolver(ctx)
        .ok()
        .and_then(|resolver| {
            resolver
                .resolve_diverse_review_panel_routes_with_health(
                    ctx.owner_user_id,
                    ctx.tenant_id,
                    None,
                    requested_models,
                    limit.max(8),
                    ctx.circuit_breaker.map(Arc::as_ref),
                )
                .ok()
        })
        .map(filter_vision_capable_candidates)
        .unwrap_or_default();
    http.retain(|(m_id, _, _)| !model_is_excluded(m_id, excluded_models));
    let mut cli = discover_local_cli_panel_candidates(ctx, None, requested_models, limit.max(4));
    cli.retain(|c| !model_is_excluded(&c.model_id, excluded_models));
    (http, cli)
}

/// Invoke one vision-capable model (trying diverse HTTP candidates first, then local_cli)
/// returning `(model_id, creator_family, parsed_json, used_vision)`.
pub(super) fn call_one_vision_model_json(
    ctx: &PaperPanelContext<'_>,
    purpose: &str,
    scope_tag: &str,
    http_cands: &[(String, String, Vec<ResolvedProviderRoute>)],
    cli_cands: &[LocalCliCandidate],
    preferred_index: usize,
    system_prompt: &str,
    user_prompt: &str,
    images: &[MessageImage],
    image_paths: &[PathBuf],
    max_tokens: u64,
    require_vision: bool,
) -> Result<(String, String, Value, bool), String> {
    let mut errors = Vec::new();
    if !http_cands.is_empty() {
        let len = http_cands.len();
        for offset in 0..len {
            let (m_id, fam, routes) = &http_cands[(preferred_index + offset) % len];
            match call_resolved_model_json(
                ctx.owner_user_id,
                ctx.data_root,
                ctx.oauth_manager,
                ctx.circuit_breaker,
                ctx.conversation_id,
                purpose,
                scope_tag,
                m_id,
                routes,
                system_prompt,
                user_prompt,
                images,
                max_tokens,
                ctx.cancel,
            ) {
                Ok((val, used_vision)) => {
                    if require_vision && (!used_vision || is_missing_image_placeholder(&val)) {
                        errors.push(format!("{m_id}: vision dropped or placeholder"));
                        continue;
                    }
                    return Ok((m_id.clone(), fam.clone(), val, used_vision));
                }
                Err(e) => errors.push(format!("{m_id}: {e}")),
            }
        }
    }
    if !cli_cands.is_empty() {
        let len = cli_cands.len();
        for offset in 0..len {
            let cand = &cli_cands[(preferred_index + offset) % len];
            match call_local_cli_model_json(
                ctx.workspace,
                ctx.conversation_id,
                cand,
                system_prompt,
                user_prompt,
                image_paths,
            ) {
                Ok((val, used_vision)) => {
                    if require_vision && (!used_vision || is_missing_image_placeholder(&val)) {
                        errors.push(format!("{} (local_cli): vision placeholder", cand.model_id));
                        continue;
                    }
                    return Ok((
                        cand.model_id.clone(),
                        cand.creator_family.clone(),
                        val,
                        used_vision,
                    ));
                }
                Err(e) => errors.push(format!("{} (local_cli): {e}", cand.model_id)),
            }
        }
    }
    Err(format!(
        "{purpose} failed across all vision routes: {}",
        errors.join(" | ")
    ))
}

/// Render an HTML figure candidate in ONE single-pass CDP Chromium session (PDF +
/// unified DOM/contrast/arrow QA + optional `VisualScene` extraction + deterministic
/// `ExactDecimal` numeric provenance grounding against `source_evidence`).
pub(crate) fn render_and_qa_html_candidate(
    workspace: &Path,
    html_raw: &str,
    pdf_out: &Path,
    png_stem: &Path,
    width_mm: f64,
    height_mm: f64,
    palette: PalettePreset,
    font_family: &str,
    visual_assets: Option<&[tofu_research::research::figure_assets::FigureVisualAsset]>,
    source_evidence: &str,
    extract_scene: bool,
) -> Result<HtmlCandidateOutcome, String> {
    let with_assets = super::paper_figure_assets::expand_candidate_assets(
        workspace,
        html_raw,
        visual_assets.unwrap_or_default(),
    )?;
    let expanded = figure_studio::expand_all_figure_macros(&with_assets);
    let req = FigureRenderRequest {
        input: FigureInput::Html { content: expanded },
        output_path: pdf_out.to_string_lossy().into_owned(),
        width_mm,
        height_mm: Some(height_mm),
        dpi: None,
        scale: None,
        margins_mm: None,
        palette: Some(
            match palette {
                PalettePreset::Editorial => "editorial",
                PalettePreset::OkabeIto => "okabe_ito",
                PalettePreset::Nature => "nature",
                PalettePreset::Acl => "acl",
            }
            .to_string(),
        ),
        font_family: Some(font_family.to_string()),
        base_font_size_pt: None,
        min_font_pt: None,
        renderer_path: None,
    };

    let bundle = figure_render::render_figure_bundle(&req, extract_scene, false)
        .map_err(|e| e.to_string())?;
    let receipt = bundle.receipt;
    let target_w_cm = width_mm / 10.0;
    let bbox_xml = run_pdftotext_bbox(pdf_out);
    let (visual_geom, graphic_audit) = match bbox_xml.as_deref() {
        Some(xml) => (
            document_engine::audit_pdf_visual_geometry(
                xml,
                document_engine::PdfVisualMode::StandaloneFigure {
                    target_width_cm: target_w_cm,
                },
            ),
            Some(run_mutool_graphic_audit(pdf_out, xml)),
        ),
        None => {
            let reason = "pdftotext -bbox-layout produced no text geometry";
            (
                document_engine::unverified_visual_geometry_audit(reason),
                Some(document_engine::unverified_graphic_geometry_audit(reason)),
            )
        }
    };
    let mut pixel_audit = Value::Null;
    let png_path = render_single_pdf_png(pdf_out, png_stem, 200);
    if let Some(ref png) = png_path {
        if let Some(pa) = audit_figure_preview_png(png, 200) {
            pixel_audit = pa;
        }
    }

    let mut issues = Vec::new();
    if let Some(ref dom) = receipt.dom_layout_audit {
        if dom.active && !dom.passed {
            issues.extend(dom.findings.clone());
        }
        // Pre-jury deterministic ExactDecimal numeric grounding check.
        if !source_evidence.trim().is_empty() && !dom.visible_texts.is_empty() {
            let grounding = audit_numeric_grounding(&dom.visible_texts, source_evidence, true);
            if !grounding.passed {
                issues.push(format!(
                    "grounding.ungrounded_numbers: visible values [{}] do not appear in source evidence (exact or ratio/% scaled)",
                    grounding.ungrounded_tokens.join(", ")
                ));
            }
        }
    }
    if visual_geom["passed"] == false {
        let n = visual_geom["total_text_overlaps"].as_u64().unwrap_or(0);
        if n > 0 {
            issues.push(format!("pdf.text_overlap: {n} overlapping text pairs"));
        }
        if visual_geom["unverified"].as_bool() == Some(true) {
            issues.push(format!(
                "pdf.visual_unverified: {}",
                visual_geom["blocking_errors"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .unwrap_or("visual geometry unverified")
            ));
        }
    }
    if let Some(ref ga) = graphic_audit {
        if ga["passed"] == false {
            let n = ga["total_graphic_overlaps"].as_u64().unwrap_or(0);
            if n > 0 {
                issues.push(format!("pdf.graphic_overlap: {n} graphic overlaps"));
            }
            if ga["unverified"].as_bool() == Some(true) {
                issues.push(format!(
                    "pdf.graphic_unverified: {}",
                    ga["blocking_errors"]
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .unwrap_or("graphic geometry unverified")
                ));
            }
        }
    }
    if pixel_audit["edge_clipped"] == true {
        issues.push(format!(
            "pixel.edge_clipped: {:?}",
            pixel_audit["clipped_edges"]
        ));
    }
    let (raster_cnt, _, raster_frac) = inspect_pdf_raster_coverage(
        pdf_out,
        visual_geom["page_width_pt"].as_f64(),
        visual_geom["page_height_pt"].as_f64(),
    );
    if visual_assets.is_none() && raster_cnt > 0 {
        issues.push(format!(
            "pdf.embedded_raster: {raster_cnt} raster image(s) covering {:.1}% of figure",
            raster_frac * 100.0
        ));
    }

    Ok(HtmlCandidateOutcome {
        pdf_path: pdf_out.to_path_buf(),
        png_path,
        det_ok: issues.is_empty(),
        issues,
        visual_geom,
        graphic_audit,
        pixel_audit,
        bbox_xml,
        dom_audit: receipt.dom_layout_audit,
        vector_scene: bundle.vector_scene,
    })
}

/// Build an optional prompt hint enabling region-scoped surgical patching (`region_patches`)
/// on refinement rounds (`round >= 2`) whenever `base_html` declares `data-region` blocks.
pub(crate) fn region_patch_prompt_hint(base_html: &str) -> Option<String> {
    let regions = extract_regions(base_html);
    if regions.is_empty() {
        return None;
    }
    let names: Vec<&str> = regions.iter().map(|r| r.region_id.as_str()).collect();
    Some(format!(
        "\n=== OPTIONAL SURGICAL REGION-PATCH MODE ===\n\
         The previous master HTML already declares semantic `data-region` blocks: [{}].\n\
         If only 1-2 regions need fixing while other regions already passed cleanly, you MAY return:\n\
         {{\"synthesis_summary\": string, \"region_patches\": [{{\"region_id\": string, \"replacement_html\": string}}], \"extra_css\": string}}\n\
         to surgically patch ONLY the failing region(s) without regressing passing panels. Otherwise return full `\"html\"`.\n",
        names.join(", ")
    ))
}

/// Resolve a synthesis model JSON response into updated HTML, preferring surgical
/// `region_patches` applied onto `base_html` when returned, else falling back to full `html`.
pub(crate) fn resolve_synthesis_html(response: &Value, base_html: Option<&str>) -> Option<String> {
    if let (Some(base), Some(patches_arr)) = (
        base_html,
        response
            .get("region_patches")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty()),
    ) {
        let patches: Vec<RegionPatch> = patches_arr
            .iter()
            .filter_map(|item| {
                let region_id = item["region_id"].as_str()?.trim().to_string();
                let replacement_html = item["replacement_html"].as_str()?.to_string();
                (!region_id.is_empty() && !replacement_html.trim().is_empty()).then_some(
                    RegionPatch {
                        region_id,
                        replacement_html,
                    },
                )
            })
            .collect();
        let extra_css = response.get("extra_css").and_then(Value::as_str);
        if !patches.is_empty() {
            if let Ok(receipt) = apply_region_patches(base, &patches, extra_css) {
                if !receipt.applied_regions.is_empty() && receipt.html.trim().len() > 40 {
                    return Some(receipt.html);
                }
            }
        }
    }
    response["html"]
        .as_str()
        .filter(|s| s.trim().len() > 40)
        .map(str::to_string)
}

/// Run an independent multi-model Dual-Channel Visual Audit (Channel 1 blind + Channel 2
/// grounded/exemplar) over one or more rendered PNGs using the shared diverse vision pool.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_shared_dual_channel_visual_jury(
    ctx: &PaperPanelContext<'_>,
    purpose_prefix: &str,
    blind_prompts: &(String, String),
    grounded_prompts: &(String, String),
    blind_imgs: &[MessageImage],
    blind_paths: &[PathBuf],
    grounded_imgs: &[MessageImage],
    grounded_paths: &[PathBuf],
    requested_models: &[String],
    jury_size: usize,
    policy: &VisualJuryPolicy,
) -> Result<VisualConsensus, String> {
    let target_judges = jury_size.clamp(1, 3);
    let (http_cands, cli_cands) =
        discover_vision_pool(ctx, requested_models, target_judges.max(3) * 3);
    if http_cands.is_empty() && cli_cands.is_empty() {
        return Err(format!(
            "no vision-capable HTTP or local_cli model routes available for {purpose_prefix}"
        ));
    }

    enum Candidate {
        Http(String, String, Vec<ResolvedProviderRoute>),
        Cli(LocalCliCandidate),
    }
    impl Candidate {
        fn model_id(&self) -> &str {
            match self {
                Self::Http(id, _, _) => id.as_str(),
                Self::Cli(c) => c.model_id.as_str(),
            }
        }
        fn family_lc(&self) -> String {
            match self {
                Self::Http(_, f, _) => f.to_ascii_lowercase(),
                Self::Cli(c) => c.creator_family.to_ascii_lowercase(),
            }
        }
    }

    let mut ordered_pool: Vec<Candidate> = Vec::new();
    let mut seen_models: HashSet<String> = HashSet::new();
    let mut seen_families: HashSet<String> = HashSet::new();
    for (m_id, fam, routes) in &http_cands {
        let fl = fam.to_ascii_lowercase();
        let ml = m_id.to_ascii_lowercase();
        if !seen_families.contains(&fl) && seen_models.insert(ml) {
            seen_families.insert(fl);
            ordered_pool.push(Candidate::Http(m_id.clone(), fam.clone(), routes.clone()));
        }
    }
    for c in &cli_cands {
        let fl = c.creator_family.to_ascii_lowercase();
        let ml = c.model_id.to_ascii_lowercase();
        if !seen_families.contains(&fl) && seen_models.insert(ml) {
            seen_families.insert(fl);
            ordered_pool.push(Candidate::Cli(c.clone()));
        }
    }
    for (m_id, fam, routes) in &http_cands {
        if seen_models.insert(m_id.to_ascii_lowercase()) {
            ordered_pool.push(Candidate::Http(m_id.clone(), fam.clone(), routes.clone()));
        }
    }
    for c in &cli_cands {
        if seen_models.insert(c.model_id.to_ascii_lowercase()) {
            ordered_pool.push(Candidate::Cli(c.clone()));
        }
    }

    let parse_verdict = |model_id: &str,
                         family: &str,
                         blind: &Value,
                         grounded: &Value|
     -> Result<VisualJudgeVerdict, String> {
        if is_missing_image_placeholder(blind) || is_missing_image_placeholder(grounded) {
            return Err(format!("{model_id}: missing-image placeholder"));
        }
        let score = |v: &Value, field: &str| {
            v.as_f64()
                .filter(|n| (1.0..=10.0).contains(n))
                .ok_or_else(|| format!("{model_id}: missing or invalid {field}"))
        };
        let message = blind["reconstructed_message"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{model_id}: missing blind reconstructed_message"))?;
        let mismatches = grounded["factual_mismatches"]
            .as_array()
            .filter(|items| items.iter().all(Value::is_string))
            .ok_or_else(|| format!("{model_id}: missing factual_mismatches array"))?;
        let combined = |key: &str| {
            let mut vals = parse_string_vec(blind.get(key));
            vals.extend(parse_string_vec(grounded.get(key)));
            vals
        };
        Ok(VisualJudgeVerdict {
            judge_model: model_id.to_string(),
            creator_family: family.to_string(),
            vision_inspected: true,
            blind_comprehension_10: score(
                blind
                    .get("blind_comprehension_10")
                    .unwrap_or(&blind["comprehension_clarity_10"]),
                "blind_comprehension_10",
            )?,
            aesthetic_craft_10: score(
                blind
                    .get("aesthetic_craft_10")
                    .unwrap_or(&blind["aesthetic_restraint_10"]),
                "aesthetic_craft_10",
            )?,
            faithfulness_10: score(
                grounded
                    .get("faithfulness_10")
                    .unwrap_or(&grounded["scientific_faithfulness_10"]),
                "faithfulness_10",
            )?,
            exemplar_alignment_10: score(
                &grounded["exemplar_alignment_10"],
                "exemplar_alignment_10",
            )?,
            reconstructed_message: message.to_string(),
            factual_mismatches: mismatches
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                .map(str::to_owned)
                .collect(),
            visual_defects: combined("visual_defects"),
            actionable_fixes: combined("actionable_fixes"),
        })
    };

    let run_one = |cand: &Candidate| -> Result<VisualJudgeVerdict, String> {
        let p_blind = format!("{purpose_prefix}:blind");
        let p_grounded = format!("{purpose_prefix}:grounded");
        match cand {
            Candidate::Http(m_id, fam, routes) => {
                let (b_val, b_vis) = call_resolved_model_json(
                    ctx.owner_user_id,
                    ctx.data_root,
                    ctx.oauth_manager,
                    ctx.circuit_breaker,
                    ctx.conversation_id,
                    &p_blind,
                    purpose_prefix,
                    m_id,
                    routes,
                    &blind_prompts.0,
                    &blind_prompts.1,
                    blind_imgs,
                    VISUAL_JURY_MAX_TOKENS,
                    ctx.cancel,
                )
                .map_err(|e| format!("{m_id}: {e}"))?;
                if !b_vis {
                    return Err(format!("{m_id}: blind pass dropped vision"));
                }
                let (g_val, g_vis) = call_resolved_model_json(
                    ctx.owner_user_id,
                    ctx.data_root,
                    ctx.oauth_manager,
                    ctx.circuit_breaker,
                    ctx.conversation_id,
                    &p_grounded,
                    purpose_prefix,
                    m_id,
                    routes,
                    &grounded_prompts.0,
                    &grounded_prompts.1,
                    grounded_imgs,
                    VISUAL_JURY_MAX_TOKENS,
                    ctx.cancel,
                )
                .map_err(|e| format!("{m_id}: {e}"))?;
                if !g_vis {
                    return Err(format!("{m_id}: grounded pass dropped vision"));
                }
                parse_verdict(m_id, fam, &b_val, &g_val)
            }
            Candidate::Cli(c) => {
                let (b_val, b_vis) = call_local_cli_model_json(
                    ctx.workspace,
                    ctx.conversation_id,
                    c,
                    &blind_prompts.0,
                    &blind_prompts.1,
                    blind_paths,
                )
                .map_err(|e| format!("{} (cli): {e}", c.model_id))?;
                if !b_vis {
                    return Err(format!("{} (cli): blind pass dropped vision", c.model_id));
                }
                let (g_val, g_vis) = call_local_cli_model_json(
                    ctx.workspace,
                    ctx.conversation_id,
                    c,
                    &grounded_prompts.0,
                    &grounded_prompts.1,
                    grounded_paths,
                )
                .map_err(|e| format!("{} (cli): {e}", c.model_id))?;
                if !g_vis {
                    return Err(format!(
                        "{} (cli): grounded pass dropped vision",
                        c.model_id
                    ));
                }
                parse_verdict(&c.model_id, &c.creator_family, &b_val, &g_val)
            }
        }
    };

    let initial_end = target_judges.min(ordered_pool.len());
    let mut verdicts = Vec::new();
    let mut failures = Vec::new();
    let mut accepted_families = HashSet::new();

    let wave1: Vec<Result<VisualJudgeVerdict, String>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for cand in &ordered_pool[..initial_end] {
            let f = &run_one;
            handles.push(scope.spawn(move || f(cand)));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("visual judge thread panicked".to_string()))
            })
            .collect()
    });
    for res in wave1 {
        match res {
            Ok(v) => {
                accepted_families.insert(v.creator_family.to_ascii_lowercase());
                verdicts.push(v);
            }
            Err(e) => failures.push(e),
        }
    }

    if verdicts.len() < target_judges && initial_end < ordered_pool.len() {
        let mut backups: Vec<usize> = (initial_end..ordered_pool.len()).collect();
        backups.sort_by_key(|&idx| {
            usize::from(accepted_families.contains(&ordered_pool[idx].family_lc()))
        });
        for idx in backups {
            if verdicts.len() >= target_judges || ctx.cancel.is_cancelled() {
                break;
            }
            let cand = &ordered_pool[idx];
            match run_one(cand) {
                Ok(v) => {
                    accepted_families.insert(v.creator_family.to_ascii_lowercase());
                    verdicts.push(v);
                }
                Err(e) => failures.push(format!("{}: {e}", cand.model_id())),
            }
        }
    }

    if verdicts.is_empty() {
        return Err(format!(
            "{purpose_prefix} failed: zero vision judges returned verified verdicts ({})",
            failures.join(" | ")
        ));
    }

    Ok(evaluate_visual_consensus(verdicts, policy))
}
