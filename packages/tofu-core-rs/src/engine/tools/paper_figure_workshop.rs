//! Autonomous 4-Stage Paper Figure Workshop, Lazy ArXiv Visual Exemplar Cache,
//! Dual-Channel Independent Multi-Model Visual Jury, and Native Editable Vector PPTX Export.
//!
//! Executes the full zero-human-intervention figure design & audit cycle:
//! - Stage 0: Resolve visual style pack (default: Qiguang Chen first-author pack) and
//!   lazily fetch/cache flagship arXiv reference figure PNGs via ToFu's shared network authority.
//! - Stage 1: Paper-grounded multi-candidate divergent generation (K=2..=4 distinct strategies,
//!   defaulting to `hybrid_visual_assets`, with `pure_vector` and pre-authorized T2I alternatives).
//! - Stage 2: Exemplar-anchored visual redraw showing each candidate side-by-side against
//!   cached Qiguang Chen (or custom) reference figure PNGs + visual style grammar.
//! - Stage 3: Independent multi-model Vision Jury region-by-region critique (`PartSelectionPlan`)
//!   and Master Vector Synthesizer recombining winning regions (or reconstructing T2I concepts
//!   into 100% pure-vector HTML+SVG + Computer Modern `{{MATH:...}}` + 314 flat icons)
//!   with monotonic closed-loop refinement.
//! - Stage 4: Dual deliverable output (`figures/<name>.pdf` embedded-font PDF with optional images
//!   and `figures/<name>.pptx` / `.pptd.json` native editable OOXML PPTX via `tofu-media-studio`)
//!   plus tamper-proof SHA-256 receipts (`.tofu/figure_audits.json` & `.tofu/figure_visual_audits.json`)
//!   and durable workshop manifest (`.tofu/figure_workshop/<stem>/manifest.json`).

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_media_studio::motion::cinema::budget::{
    read_ledger_total_usd, record_spend_and_check_budget, LedgerEntry, MediaSpendKind,
};
use tofu_media_studio::slides::figure_pptx::export_figure_scene_to_pptx;
use tofu_paper::figure_audit_receipt::sha256_file_hex;
use tofu_paper::figure_visual_audit_receipt::{
    self, upsert_visual_receipt_entry, FigureVisualAuditReceiptEntry,
};
use tofu_research::research::figure_depth_audit::{self, FigureRole, PanelAlignment};
use tofu_research::research::figure_exemplars::{
    normalize_figure_category, resolve_exemplar_pack, select_exemplars_for_category,
    CustomExemplarOverride, FigureExemplarPack,
};
use tofu_research::research::figure_render::{self, FigureInput, FigureRenderRequest};
use tofu_research::research::figure_studio;
use tofu_research::research::figure_workshop::{
    aggregate_comparative_jury, build_dual_channel_blind_prompts,
    build_dual_channel_grounded_prompts, build_stage1_candidate_prompts,
    build_stage2_redraw_prompts, build_stage3_comparative_jury_prompts,
    build_stage3_master_synthesis_prompts, divergent_strategies_for_category,
    evaluate_dual_channel_visual_consensus, is_monotonic_figure_improvement, CandidateCriticScore,
    ComparativeJuryBallot, DualChannelJudgeVerdict, DualChannelVisualConsensus,
    FigureCandidateRecord, FigureWorkshopManifest, FigureWorkshopTrack, PartSelectionPlan,
    RegionVote, SynthesisRevisionRecord, FIGURE_WORKSHOP_MANIFEST_SCHEMA,
};
use tofu_research::research::figures::PalettePreset;

use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::types::MessageImage;

use super::fs_ops::resolve_confined_path;
use super::media_inspect::load_sheet_as_verified_image;
use super::paper_panel::{
    call_local_cli_model_json, call_resolved_model_json, is_missing_image_placeholder,
    parse_excluded_model_set, parse_requested_models_with_single, parse_string_vec,
    write_json_atomic, LocalCliCandidate, PaperPanelContext,
};
use super::paper_studio::{
    self, figure_receipt_root_for, now_millis_studio, record_figure_audit_receipt, rel_display,
    render_single_pdf_png, run_paper_subprocess, PaperStudioContext,
};
use super::visual_runtime::{
    call_one_vision_model_json as shared_call_one_vision_model_json, discover_vision_pool_filtered,
    region_patch_prompt_hint, render_and_qa_html_candidate, resolve_synthesis_html,
};
use super::SessionRole;

const WORKSHOP_DESIGNER_MAX_TOKENS: u64 = 12_288;
const WORKSHOP_JURY_MAX_TOKENS: u64 = 8_192;
const WORKSHOP_EXEMPLAR_MAX_PDF_BYTES: usize = 28 * 1024 * 1024;
const STANDING_FIGURE_BUDGET_REL: &str = ".tofu_cinema/standing_figure_budget.json";
const DEFAULT_T2I_UNIT_COST_USD: f64 = 0.08;

/// Parse optional project-level exemplar pack override fields from tool arguments.
pub(super) fn parse_exemplar_override(args: &Value) -> CustomExemplarOverride {
    let pack_id = args
        .get("exemplar_pack")
        .or_else(|| args.get("style_pack"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let custom_author = args
        .get("custom_exemplar_author")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let custom_arxiv_ids = parse_string_vec(
        args.get("custom_exemplar_arxiv_ids")
            .or_else(|| args.get("reference_arxiv_ids")),
    );
    let custom_reference_pages = args
        .get("custom_reference_pages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter(|&p| (1..=40).contains(&p))
                .map(|p| p as u32)
                .collect()
        })
        .unwrap_or_default();
    let custom_style_notes = args
        .get("custom_style_notes")
        .or_else(|| args.get("style_notes"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let custom_reference_images = parse_string_vec(
        args.get("custom_reference_images")
            .or_else(|| args.get("reference_images")),
    );
    CustomExemplarOverride {
        pack_id,
        custom_author,
        custom_arxiv_ids,
        custom_reference_pages,
        custom_style_notes,
        custom_reference_images,
    }
}

/// Resolve cached visual exemplar PNGs for `pack` and `category`.
///
/// Never commits copyrighted arXiv PDFs/images to git: downloads missing reference
/// arXiv PDFs lazily via ToFu's single network authority (`paper_domain::http_get_bytes`)
/// into `<data_root>/cache/figure_exemplars/<pack_id>/<arxiv_id>/` and renders the
/// paper's flagship `reference_pages` at 150 DPI via `pdftoppm`. Offline or unreachable
/// arXiv gracefully degrades to whatever cached/local images exist (still passing full
/// textual visual grammar).
pub(super) fn ensure_exemplar_reference_images(
    workspace: &Path,
    data_root: Option<&Path>,
    pack: &FigureExemplarPack,
    category: &str,
    custom_local_images: &[String],
    fetch_online: bool,
    max_images: usize,
) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let cap = max_images.clamp(1, 4);

    // 1. User-supplied local reference images (strictly confined to workspace).
    for raw in custom_local_images {
        if out.len() >= cap {
            break;
        }
        if let Ok(p) = resolve_confined_path(workspace, raw) {
            if p.is_file() && seen.insert(p.clone()) {
                out.push((format!("custom:{}", rel_display(workspace, &p)), p));
            }
        }
    }
    if out.len() >= cap {
        return out;
    }

    let cache_base = data_root
        .map(|d| d.join("cache").join("figure_exemplars"))
        .unwrap_or_else(|| std::env::temp_dir().join("tofu-figure-exemplars"));
    let matched_papers = select_exemplars_for_category(pack, category, 3);

    for paper in matched_papers {
        if out.len() >= cap {
            break;
        }
        let safe_id: String = paper
            .arxiv_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect();
        if safe_id.is_empty() {
            continue;
        }
        let paper_dir = cache_base.join(&pack.id).join(&safe_id);
        let first_page = paper.reference_pages.first().copied().unwrap_or(1);
        let cached_png = paper_dir.join(format!("page_{first_page}.png"));
        if cached_png.is_file() {
            if seen.insert(cached_png.clone()) {
                out.push((
                    format!(
                        "{} arXiv:{} p.{}",
                        paper.first_author, paper.arxiv_id, first_page
                    ),
                    cached_png,
                ));
            }
            continue;
        }
        if !fetch_online {
            continue;
        }
        if std::fs::create_dir_all(&paper_dir).is_err() {
            continue;
        }
        let pdf_path = paper_dir.join("paper.pdf");
        if !pdf_path.is_file() {
            let Ok(bytes) = super::paper_domain::http_get_bytes(
                &paper.urls.arxiv_pdf,
                WORKSHOP_EXEMPLAR_MAX_PDF_BYTES,
            ) else {
                continue;
            };
            if !bytes.starts_with(b"%PDF-") {
                continue;
            }
            let tmp = paper_dir.join("paper.pdf.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &pdf_path);
            }
        }
        if !pdf_path.is_file() {
            continue;
        }
        for &page in paper.reference_pages.iter().take(1) {
            let stem = paper_dir.join(format!("page_{page}"));
            let mut cmd = std::process::Command::new("pdftoppm");
            cmd.args([
                "-png",
                "-r",
                "150",
                "-f",
                &page.to_string(),
                "-l",
                &page.to_string(),
                "-singlefile",
                "--",
            ])
            .arg(&pdf_path)
            .arg(&stem);
            if let Ok(res) = run_paper_subprocess(
                &mut cmd,
                Duration::from_secs(25),
                256 * 1024,
                "pdftoppm-exemplar-cache",
            ) {
                let png = stem.with_extension("png");
                if res.status.success() && png.is_file() && seen.insert(png.clone()) {
                    out.push((
                        format!("{} arXiv:{} p.{}", paper.first_author, paper.arxiv_id, page),
                        png,
                    ));
                }
            }
        }
    }
    out
}

/// Export an HTML/SVG figure source (with `{{MATH:...}}` & `{{ICON:...}}` auto-expanded)
/// into a native editable vector `.pptx` (plus optional `.pptd.json`) using Chromium DOM
/// scene extraction + `tofu-media-studio`'s single OOXML writer.
pub(super) fn export_source_to_editable_pptx(
    workspace: &Path,
    source: &str,
    is_html: bool,
    width_mm: f64,
    height_mm: f64,
    palette: PalettePreset,
    font_family: &str,
    pptx_out_path: &Path,
    pptd_out_path: Option<&Path>,
    scale: f64,
    figure_title: Option<&str>,
) -> Result<Value, String> {
    let (with_assets, _) =
        super::paper_figure_assets::expand_workspace_asset_placeholders(workspace, source)?;
    let expanded = figure_studio::expand_all_figure_macros(&with_assets);
    let figure_input = if is_html {
        FigureInput::Html { content: expanded }
    } else {
        FigureInput::Svg { content: expanded }
    };
    let req = FigureRenderRequest {
        input: figure_input,
        output_path: pptx_out_path
            .with_extension("pdf")
            .to_string_lossy()
            .into_owned(),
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
    let scene = figure_render::extract_figure_vector_scene(&req)
        .map_err(|e| format!("vector scene extraction failed: {e}"))?;
    let scene_val = serde_json::to_value(&scene)
        .map_err(|e| format!("failed to serialize FigureVectorScene: {e}"))?;
    export_figure_scene_to_pptx(
        &scene_val,
        pptx_out_path,
        pptd_out_path,
        scale,
        figure_title,
    )
    .map_err(|e| format!("native vector PPTX export failed: {e}"))
}

/// Standalone `paper_figure(action='export_pptx')` handler: turns HTML/SVG/spec/blueprint
/// or an existing `.html`/`.svg` file into a native editable vector `.pptx` + `.pptd.json`.
pub(super) fn run_paper_figure_export_pptx(
    workspace: &Path,
    args: &Value,
    palette: PalettePreset,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let raw_out = args
        .get("pptx_path")
        .or_else(|| args.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_figure(action='export_pptx') requires 'out_path' or 'pptx_path' ending in '.pptx'"
                .to_string()
        })?;
    let mut pptx_path = resolve_confined_path(workspace, raw_out)?;
    if pptx_path
        .extension()
        .and_then(|e| e.to_str())
        .is_none_or(|e| !e.eq_ignore_ascii_case("pptx"))
    {
        pptx_path.set_extension("pptx");
    }
    let pptd_path = pptx_path.with_extension("pptd.json");
    let scale = args
        .get("pptx_scale")
        .or_else(|| args.get("scale"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let title = args
        .get("title")
        .or_else(|| args.get("label"))
        .and_then(Value::as_str);
    let font_family = args
        .get("font_family")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Inter");

    let (source, is_html, default_w_mm, default_h_mm) = if let Some(raw_src) = args
        .get("source")
        .or_else(|| args.get("html"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        (raw_src.to_string(), true, 165.0, 74.0)
    } else if let Some(raw_svg) = args
        .get("svg")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        (raw_svg.to_string(), false, 165.0, 74.0)
    } else if let Some(src_file) = args
        .get("source_path")
        .or_else(|| args.get("html_path"))
        .or_else(|| args.get("svg_path"))
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("figure_path"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let p = resolve_confined_path(workspace, src_file)?;
        let raw = std::fs::read_to_string(&p)
            .map_err(|e| format!("failed reading source file {src_file}: {e}"))?;
        let is_h = !p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
        (raw, is_h, 165.0, 74.0)
    } else if let Some(spec_val) = args.get("spec").filter(|v| v.is_object()) {
        if let Ok(bp) = serde_json::from_value::<
            tofu_research::research::figure_blueprints::FigureBlueprintSpec,
        >(spec_val.clone())
        {
            let html =
                tofu_research::research::figure_blueprints::compile_figure_blueprint_html(&bp)?;
            (html, true, bp.width_mm, bp.height_mm)
        } else if let Ok(ds) =
            serde_json::from_value::<figure_studio::DiagramSpec>(spec_val.clone())
        {
            let html = figure_studio::compile_diagram_html(&ds)?;
            (html, true, ds.width_mm, ds.height_mm)
        } else {
            return Err(
                    "paper_figure(action='export_pptx') 'spec' is neither a valid FigureBlueprintSpec nor DiagramSpec"
                        .to_string(),
                );
        }
    } else {
        return Err(
                "paper_figure(action='export_pptx') requires 'source'/'html'/'svg', 'source_path', or 'spec'"
                    .to_string(),
            );
    };

    let width_mm = args
        .get("width_mm")
        .and_then(Value::as_f64)
        .unwrap_or(default_w_mm);
    let height_mm = args
        .get("height_mm")
        .and_then(Value::as_f64)
        .unwrap_or(default_h_mm);

    let receipt = export_source_to_editable_pptx(
        workspace,
        &source,
        is_html,
        width_mm,
        height_mm,
        palette,
        font_family,
        &pptx_path,
        Some(&pptd_path),
        scale,
        title,
    )?;
    let out = json!({
        "ok": true,
        "action": "export_pptx",
        "pptx_path": rel_display(workspace, &pptx_path),
        "pptd_path": rel_display(workspace, &pptd_path),
        "width_mm": width_mm,
        "height_mm": height_mm,
        "export": receipt,
    });
    Ok((out.to_string(), None))
}

/// Thin delegate to shared multi-model vision JSON dispatch (`visual_runtime`).
#[allow(clippy::too_many_arguments)]
fn call_one_vision_model_json(
    ctx: &PaperPanelContext<'_>,
    purpose: &str,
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
    shared_call_one_vision_model_json(
        ctx,
        purpose,
        "figure_workshop",
        http_cands,
        cli_cands,
        preferred_index,
        system_prompt,
        user_prompt,
        images,
        image_paths,
        max_tokens,
        require_vision,
    )
}

fn render_asset_to_png_for_vision(asset_path: &Path, out_stem: &Path, dpi: u32) -> Option<PathBuf> {
    let ext = asset_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "pdf" {
        render_single_pdf_png(asset_path, out_stem, dpi)
    } else if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") && asset_path.is_file() {
        Some(asset_path.to_path_buf())
    } else {
        None
    }
}

// At native PDF page size the blind proof has one pixel per CSS px. Use a
// second stem: overwriting the first file would silently enlarge local CLI votes.
const CSS_PIXELS_PER_INCH: u32 = 96;
const GROUNDED_DETAIL_DPI: u32 = 180;

fn load_jury_view(asset: &Path, stem: &Path, dpi: u32) -> Result<(PathBuf, MessageImage), String> {
    let path = render_asset_to_png_for_vision(asset, stem, dpi).ok_or_else(|| {
        format!(
            "cannot render {} at {dpi} DPI for visual jury",
            asset.display()
        )
    })?;
    let image = load_sheet_as_verified_image(&path)
        .ok_or_else(|| format!("cannot load verified image {}", path.display()))?;
    Ok((path, image))
}

// A preview is optional and may be from another pass. Only the recorded
// artifact identifies the drawing whose source can be reused in synthesis.
fn candidate_proof(
    workspace: &Path,
    rec: &FigureCandidateRecord,
    stem: &Path,
) -> Result<(PathBuf, MessageImage), String> {
    load_jury_view(
        &workspace.join(&rec.artifact_path),
        stem,
        CSS_PIXELS_PER_INCH,
    )
}

fn attached_exemplars(
    refs: &[(String, PathBuf)],
) -> impl Iterator<Item = (&String, &PathBuf, MessageImage)> {
    refs.iter()
        .filter_map(|(label, path)| {
            load_sheet_as_verified_image(path).map(|img| (label, path, img))
        })
        .take(2)
}

fn parse_dual_channel_verdict(
    model_id: &str,
    family: &str,
    blind: &Value,
    grounded: &Value,
) -> Result<DualChannelJudgeVerdict, String> {
    // Invalid evidence is a failed judge, not an estimated score. Let the
    // existing failover wave try another model from the pool.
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
        .or_else(|| blind["reconstructed_mechanism"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{model_id}: missing blind reconstruction"))?;
    let mismatches = grounded["factual_mismatches"]
        .as_array()
        .filter(|items| items.iter().all(Value::is_string))
        .ok_or_else(|| format!("{model_id}: missing or invalid factual_mismatches"))?;
    let combined = |key: &str| {
        let mut values = parse_string_vec(blind.get(key));
        values.extend(parse_string_vec(grounded.get(key)));
        values
    };
    Ok(DualChannelJudgeVerdict {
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
        scientific_faithfulness_10: score(
            &grounded["scientific_faithfulness_10"],
            "scientific_faithfulness_10",
        )?,
        exemplar_alignment_10: score(&grounded["exemplar_alignment_10"], "exemplar_alignment_10")?,
        reconstructed_message: message.to_string(),
        factual_mismatches: mismatches
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_affirmative_no_mismatch(s))
            .map(str::to_owned)
            .collect(),
        visual_defects: combined("visual_defects"),
        actionable_fixes: combined("actionable_fixes"),
    })
}

/// Pure read-only Dual-Channel Independent Multi-Model Visual Evaluation for ONE figure
/// asset (no receipt file mutation, safe to run concurrently across multiple figures).
#[allow(clippy::too_many_arguments)]
fn evaluate_dual_channel_visual_audit_for_figure(
    ctx: &PaperPanelContext<'_>,
    asset_path: &Path,
    figure_label: Option<String>,
    category: &str,
    caption_text: &str,
    manuscript_excerpt: &str,
    pack: &FigureExemplarPack,
    exemplar_images: &[(String, PathBuf)],
    requested_models: &[String],
    excluded_models: &HashSet<String>,
    jury_size: usize,
    require_multi_family: bool,
    pptx_rel_path: Option<String>,
) -> Result<(DualChannelVisualConsensus, FigureVisualAuditReceiptEntry), String> {
    let sha = sha256_file_hex(asset_path)
        .ok_or_else(|| format!("cannot hash figure asset {}", asset_path.display()))?;
    let tmp_dir = tempfile::Builder::new()
        .prefix("tofu-dual-vis-audit-")
        .tempdir()
        .map_err(|e| format!("tempdir failed: {e}"))?;
    let (blind_png, blind_img) = load_jury_view(
        asset_path,
        &tmp_dir.path().join("proof"),
        CSS_PIXELS_PER_INCH,
    )?;
    let (detail_png, detail_img) = load_jury_view(
        asset_path,
        &tmp_dir.path().join("detail"),
        GROUNDED_DETAIL_DPI,
    )?;
    let mut grounded_imgs = vec![detail_img];
    let mut grounded_paths = vec![detail_png];
    let mut exemplar_labels = Vec::new();
    for (lbl, ep, img) in attached_exemplars(exemplar_images) {
        grounded_imgs.push(img);
        grounded_paths.push(ep.clone());
        exemplar_labels.push(lbl.clone());
    }

    let (http_cands, cli_cands) =
        discover_vision_pool_filtered(ctx, requested_models, excluded_models, jury_size.max(3) * 3);
    if http_cands.is_empty() && cli_cands.is_empty() {
        return Err(
            "no vision-capable HTTP or local_cli model routes available for dual-channel visual figure audit"
                .to_string(),
        );
    }

    // Order all candidates with distinct creator families first so wave 1 is maximally
    // independent, while retaining all remaining HTTP and local_cli candidates for failover
    // if any initial judge rejects images, hits token limits, or returns a placeholder.
    let target_judges = jury_size.clamp(1, 3);
    enum VisualJudgeCandidate {
        Http(String, String, Vec<ResolvedProviderRoute>),
        Cli(LocalCliCandidate),
    }
    impl VisualJudgeCandidate {
        fn model_id(&self) -> &str {
            match self {
                Self::Http(id, _, _) => id.as_str(),
                Self::Cli(c) => c.model_id.as_str(),
            }
        }
        fn family_lc(&self) -> String {
            match self {
                Self::Http(_, fam, _) => fam.to_ascii_lowercase(),
                Self::Cli(c) => c.creator_family.to_ascii_lowercase(),
            }
        }
    }

    let mut ordered_pool: Vec<VisualJudgeCandidate> = Vec::new();
    let mut seen_models: HashSet<String> = HashSet::new();
    let mut seen_families: HashSet<String> = HashSet::new();
    for (m_id, fam, routes) in &http_cands {
        let fam_lc = fam.to_ascii_lowercase();
        let mid_lc = m_id.to_ascii_lowercase();
        if !seen_families.contains(&fam_lc) && seen_models.insert(mid_lc) {
            seen_families.insert(fam_lc);
            ordered_pool.push(VisualJudgeCandidate::Http(
                m_id.clone(),
                fam.clone(),
                routes.clone(),
            ));
        }
    }
    for cand in &cli_cands {
        let fam_lc = cand.creator_family.to_ascii_lowercase();
        let mid_lc = cand.model_id.to_ascii_lowercase();
        if !seen_families.contains(&fam_lc) && seen_models.insert(mid_lc) {
            seen_families.insert(fam_lc);
            ordered_pool.push(VisualJudgeCandidate::Cli(cand.clone()));
        }
    }
    for (m_id, fam, routes) in &http_cands {
        let mid_lc = m_id.to_ascii_lowercase();
        if seen_models.insert(mid_lc) {
            ordered_pool.push(VisualJudgeCandidate::Http(
                m_id.clone(),
                fam.clone(),
                routes.clone(),
            ));
        }
    }
    for cand in &cli_cands {
        let mid_lc = cand.model_id.to_ascii_lowercase();
        if seen_models.insert(mid_lc) {
            ordered_pool.push(VisualJudgeCandidate::Cli(cand.clone()));
        }
    }

    let (blind_sys, blind_user) = build_dual_channel_blind_prompts();
    let (grounded_sys, grounded_user) = build_dual_channel_grounded_prompts(
        category,
        figure_label.as_deref(),
        caption_text,
        manuscript_excerpt,
        pack,
        &exemplar_labels,
    );

    let run_one_candidate =
        |cand: &VisualJudgeCandidate| -> Result<DualChannelJudgeVerdict, String> {
            match cand {
                VisualJudgeCandidate::Http(m_id, fam, routes) => {
                    if ctx.cancel.is_cancelled() {
                        return Err("visual audit cancelled".into());
                    }
                    let memo = ctx.visual_memo.and_then(|cache| {
                        super::paper_reuse::visual_key(
                            &[
                                &sha,
                                m_id,
                                fam,
                                &blind_sys,
                                &blind_user,
                                &grounded_sys,
                                &grounded_user,
                            ],
                            routes,
                            std::iter::once(&blind_img).chain(&grounded_imgs),
                        )
                        .map(|key| (cache, key))
                    });
                    if let Some(hit) = memo.as_ref().and_then(|(cache, key)| cache.lookup(key)) {
                        return Ok(hit);
                    }
                    let (blind_v, used_v1) = call_resolved_model_json(
                        ctx.owner_user_id,
                        ctx.data_root,
                        ctx.oauth_manager,
                        ctx.circuit_breaker,
                        ctx.conversation_id,
                        "figure_visual_audit:blind",
                        "dual_channel_visual_audit",
                        m_id,
                        routes,
                        &blind_sys,
                        &blind_user,
                        std::slice::from_ref(&blind_img),
                        WORKSHOP_JURY_MAX_TOKENS,
                        ctx.cancel,
                    )
                    .map_err(|e| format!("{m_id}: {e}"))?;
                    if !used_v1 || is_missing_image_placeholder(&blind_v) {
                        return Err(format!(
                        "{m_id}: vision dropped (used_vision={used_v1}) or missing-image placeholder"
                    ));
                    }
                    let (grounded_v, saw_detail) = call_resolved_model_json(
                        ctx.owner_user_id,
                        ctx.data_root,
                        ctx.oauth_manager,
                        ctx.circuit_breaker,
                        ctx.conversation_id,
                        "figure_visual_audit:grounded",
                        "dual_channel_visual_audit",
                        m_id,
                        routes,
                        &grounded_sys,
                        &grounded_user,
                        &grounded_imgs,
                        WORKSHOP_JURY_MAX_TOKENS,
                        ctx.cancel,
                    )
                    .map_err(|e| format!("{m_id}: grounded audit: {e}"))?;
                    if !saw_detail {
                        return Err(format!("{m_id}: grounded audit dropped vision"));
                    }
                    let verdict = parse_dual_channel_verdict(m_id, fam, &blind_v, &grounded_v)?;
                    if let Some((cache, key)) = memo {
                        if !ctx.cancel.is_cancelled() {
                            cache.remember(key, &verdict);
                        }
                    }
                    Ok(verdict)
                }
                VisualJudgeCandidate::Cli(c) => {
                    let (blind_v, used_v1) = call_local_cli_model_json(
                        ctx.workspace,
                        ctx.conversation_id,
                        c,
                        &blind_sys,
                        &blind_user,
                        std::slice::from_ref(&blind_png),
                    )
                    .map_err(|e| format!("{} (local_cli): {e}", c.model_id))?;
                    if !used_v1 || is_missing_image_placeholder(&blind_v) {
                        return Err(format!(
                        "{} (local_cli): vision dropped (used_vision={used_v1}) or missing-image placeholder",
                        c.model_id
                    ));
                    }
                    let (grounded_v, saw_detail) = call_local_cli_model_json(
                        ctx.workspace,
                        ctx.conversation_id,
                        c,
                        &grounded_sys,
                        &grounded_user,
                        &grounded_paths,
                    )
                    .map_err(|e| format!("{} (local_cli): grounded audit: {e}", c.model_id))?;
                    if !saw_detail {
                        return Err(format!(
                            "{} (local_cli): grounded audit dropped vision",
                            c.model_id
                        ));
                    }
                    parse_dual_channel_verdict(
                        &c.model_id,
                        &c.creator_family,
                        &blind_v,
                        &grounded_v,
                    )
                }
            }
        };

    let mut verdicts: Vec<DualChannelJudgeVerdict> = Vec::new();
    let mut failure_reasons: Vec<String> = Vec::new();
    let mut accepted_families: HashSet<String> = HashSet::new();
    let initial_end = target_judges.min(ordered_pool.len());

    // Wave 1: run the initial diverse set in parallel for low latency.
    let wave1_results: Vec<Result<DualChannelJudgeVerdict, String>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for cand in &ordered_pool[..initial_end] {
            let run_ref = &run_one_candidate;
            handles.push(scope.spawn(move || run_ref(cand)));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("visual judge worker thread panicked".to_string()))
            })
            .collect()
    });
    for res in wave1_results {
        match res {
            Ok(v) => {
                accepted_families.insert(v.creator_family.to_ascii_lowercase());
                verdicts.push(v);
            }
            Err(e) => failure_reasons.push(e),
        }
    }

    // Failover waves: if any initial judge failed or dropped vision, try remaining pool
    // candidates (prioritizing unseen creator families first) until we reach target_judges.
    if verdicts.len() < target_judges && initial_end < ordered_pool.len() {
        let mut backup_indices: Vec<usize> = (initial_end..ordered_pool.len()).collect();
        backup_indices.sort_by_key(|&idx| {
            usize::from(accepted_families.contains(&ordered_pool[idx].family_lc()))
        });
        for idx in backup_indices {
            if verdicts.len() >= target_judges || ctx.cancel.is_cancelled() {
                break;
            }
            let cand = &ordered_pool[idx];
            match run_one_candidate(cand) {
                Ok(v) => {
                    accepted_families.insert(v.creator_family.to_ascii_lowercase());
                    verdicts.push(v);
                }
                Err(e) => failure_reasons.push(format!("{}: {e}", cand.model_id())),
            }
        }
    }

    if verdicts.is_empty() {
        let detail = if failure_reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", failure_reasons.join(" | "))
        };
        return Err(format!(
            "dual-channel visual figure audit failed: zero vision judges returned verified image verdicts{detail}"
        ));
    }

    let consensus = evaluate_dual_channel_visual_consensus(verdicts, require_multi_family);
    let receipt_root = figure_receipt_root_for(ctx.workspace, asset_path);
    let entry = FigureVisualAuditReceiptEntry::from_consensus(
        rel_display(&receipt_root, asset_path),
        sha,
        figure_label,
        normalize_figure_category(Some(category)).to_string(),
        pack.id.clone(),
        &consensus,
        pptx_rel_path,
        now_millis_studio(),
    );
    Ok((consensus, entry))
}

/// Run the Dual-Channel Independent Multi-Model Visual Audit on ONE figure asset,
/// returning its verified `DualChannelVisualConsensus` and persisting a tamper-proof
/// SHA-256 receipt in `<receipt_root>/.tofu/figure_visual_audits.json`.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_dual_channel_visual_audit_for_figure(
    ctx: &PaperPanelContext<'_>,
    project_dir: &Path,
    asset_path: &Path,
    figure_label: Option<String>,
    category: &str,
    caption_text: &str,
    manuscript_excerpt: &str,
    pack: &FigureExemplarPack,
    exemplar_images: &[(String, PathBuf)],
    requested_models: &[String],
    excluded_models: &HashSet<String>,
    jury_size: usize,
    require_multi_family: bool,
    pptx_rel_path: Option<String>,
) -> Result<(DualChannelVisualConsensus, FigureVisualAuditReceiptEntry), String> {
    let (consensus, entry) = evaluate_dual_channel_visual_audit_for_figure(
        ctx,
        asset_path,
        figure_label,
        category,
        caption_text,
        manuscript_excerpt,
        pack,
        exemplar_images,
        requested_models,
        excluded_models,
        jury_size,
        require_multi_family,
        pptx_rel_path,
    )?;
    let receipt_root = figure_receipt_root_for(ctx.workspace, asset_path);
    persist_reviewed_figure(&receipt_root, asset_path, entry.clone())?;
    if project_dir != receipt_root && asset_path.starts_with(project_dir) {
        let mut proj_entry = entry.clone();
        proj_entry.asset_rel_path = rel_display(project_dir, asset_path);
        upsert_visual_receipt_entry(project_dir, proj_entry)?;
    }
    Ok((consensus, entry))
}

// Promotion can change the filename, never the content the judges actually saw.
fn persist_reviewed_figure(
    root: &Path,
    asset: &Path,
    mut receipt: FigureVisualAuditReceiptEntry,
) -> Result<(), String> {
    if sha256_file_hex(asset).as_ref() != Some(&receipt.asset_sha256) {
        return Err(format!(
            "{} no longer matches the visually reviewed figure",
            asset.display()
        ));
    }
    receipt.asset_rel_path = rel_display(root, asset);
    upsert_visual_receipt_entry(root, receipt)
}

/// Audit all main-body figures in a manuscript project via the Dual-Channel Multi-Model
/// Visual Jury, writing SHA-256-bound receipts into `.tofu/figure_visual_audits.json`
/// (and mirroring `.tofu/blind_figure_audit.json` for backward compatibility).
pub(super) fn run_manuscript_visual_figure_audit(
    ctx: &PaperPanelContext<'_>,
    project_dir: &Path,
    main_tex: &Path,
    fig_paths: &[PathBuf],
    manuscript_excerpt: &str,
    args: &Value,
) -> Result<Value, String> {
    let ov = parse_exemplar_override(args);
    let pack = resolve_exemplar_pack(Some(&ov));
    let fetch_online = args
        .get("fetch_exemplars")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let requested_models = parse_requested_models_with_single(args);
    let excluded_models = parse_excluded_model_set(args);
    let jury_size = args
        .get("jury_size")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .clamp(1, 3) as usize;
    let require_multi = args
        .get("require_multi_family")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let assembled_tex = paper_studio::assemble_expanded_tex(project_dir, main_tex);

    let exemplar_imgs = ensure_exemplar_reference_images(
        ctx.workspace,
        ctx.data_root,
        &pack,
        "method_architecture",
        &ov.custom_reference_images,
        fetch_online,
        2,
    );

    // Evaluate all figures in parallel (pure read-only vision judge calls) and then
    // persist SHA-256 receipts sequentially in deterministic figure order so shared
    // `.tofu/figure_visual_audits.json` writes never race.
    let audit_inputs: Vec<(PathBuf, String, String, &'static str, Option<String>)> = fig_paths
        .iter()
        .take(8)
        .map(|fig_path| {
            let rel_fig = rel_display(ctx.workspace, fig_path);
            let stem = fig_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("fig");
            let caption = extract_caption_near_graphic(&assembled_tex, stem);
            let category = infer_category_from_name_and_caption(stem, &caption);
            let pptx_cand = fig_path.with_extension("pptx");
            let pptx_rel = pptx_cand
                .is_file()
                .then(|| rel_display(project_dir, &pptx_cand));
            (fig_path.clone(), rel_fig, caption, category, pptx_rel)
        })
        .collect();

    let eval_outcomes: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = audit_inputs
            .iter()
            .map(|(fig_path, rel_fig, caption, category, pptx_rel)| {
                let pack_ref = &pack;
                let ex_ref = &exemplar_imgs;
                let req_ref = &requested_models;
                let exc_ref = &excluded_models;
                scope.spawn(move || {
                    let res = evaluate_dual_channel_visual_audit_for_figure(
                        ctx,
                        fig_path,
                        None,
                        category,
                        caption,
                        manuscript_excerpt,
                        pack_ref,
                        ex_ref,
                        req_ref,
                        exc_ref,
                        jury_size,
                        require_multi,
                        pptx_rel.clone(),
                    );
                    (fig_path.clone(), rel_fig.clone(), *category, res)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let mut results = Vec::new();
    let mut failed_figures = Vec::new();
    for (fig_path, rel_fig, category, outcome) in eval_outcomes {
        match outcome {
            Ok((consensus, entry)) => {
                let receipt_root = figure_receipt_root_for(ctx.workspace, &fig_path);
                let _ = persist_reviewed_figure(&receipt_root, &fig_path, entry.clone());
                if project_dir != receipt_root && fig_path.starts_with(project_dir) {
                    let mut proj_entry = entry;
                    proj_entry.asset_rel_path = rel_display(project_dir, &fig_path);
                    let _ = upsert_visual_receipt_entry(project_dir, proj_entry);
                }
                if !consensus.passed {
                    failed_figures.push(format!(
                        "{rel_fig} (blind={:.1}, aesthetic={:.1}, faithful={:.1}, exemplar={:.1})",
                        consensus.mean_blind_comprehension_10,
                        consensus.mean_aesthetic_craft_10,
                        consensus.mean_scientific_faithfulness_10,
                        consensus.mean_exemplar_alignment_10
                    ));
                }
                results.push(json!({
                    "figure": rel_fig,
                    "category": category,
                    "passed": consensus.passed,
                    "unbiased_multi_model": consensus.unbiased_multi_model,
                    "judge_count": consensus.judge_count,
                    "distinct_vision_families": consensus.distinct_vision_families,
                    "comprehension_clarity_10": consensus.mean_blind_comprehension_10,
                    "aesthetic_craft_10": consensus.mean_aesthetic_craft_10,
                    "scientific_faithfulness_10": consensus.mean_scientific_faithfulness_10,
                    "exemplar_alignment_10": consensus.mean_exemplar_alignment_10,
                    "composite_10": consensus.composite_10,
                    "blocking_reasons": consensus.blocking_reasons,
                    "prioritized_fixes": consensus.prioritized_fixes,
                    "judges": consensus.judges,
                }));
            }
            Err(e) => {
                failed_figures.push(format!("{rel_fig} (error: {e})"));
                results.push(json!({
                    "figure": rel_fig,
                    "passed": false,
                    "error": e,
                }));
            }
        }
    }
    if results.is_empty() {
        return Err("no figures audited by dual-channel visual jury".to_string());
    }
    let report = json!({
        "ok": true,
        "action": "blind_figure_check",
        "schema": figure_visual_audit_receipt::FIGURE_VISUAL_AUDIT_SCHEMA,
        "exemplar_pack": pack.id,
        "passed": failed_figures.is_empty(),
        "checked_figures": results.len(),
        "failed_figures": failed_figures,
        "results": results,
    });
    let _ = write_json_atomic(&project_dir.join(".tofu/blind_figure_audit.json"), &report);
    Ok(report)
}

fn extract_caption_near_graphic(tex: &str, stem: &str) -> String {
    if let Some(pos) = tex.find(stem) {
        let start = pos.saturating_sub(400);
        let end = (pos + 1600).min(tex.len());
        let slice = &tex[start..end];
        if let Some(cap_pos) = slice.find("\\caption{") {
            let rest = &slice[cap_pos + 9..];
            let mut depth = 1usize;
            let mut end_idx = rest.len();
            for (i, ch) in rest.char_indices() {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end_idx = i;
                        break;
                    }
                }
            }
            return rest[..end_idx].trim().to_string();
        }
    }
    String::new()
}

fn infer_category_from_name_and_caption(stem: &str, caption: &str) -> &'static str {
    let hay = format!("{stem} {caption}").to_ascii_lowercase();
    if hay.contains("ablat")
        || hay.contains("scal")
        || hay.contains("pareto")
        || hay.contains("result")
        || hay.contains("accuracy")
        || hay.contains("benchmark")
        || hay.contains("heatmap")
    {
        "result_chart"
    } else if hay.contains("motivat")
        || hay.contains("problem")
        || hay.contains("hero")
        || hay.contains("teaser")
        || hay.contains("contrast")
    {
        "problem_story"
    } else if hay.contains("mechan")
        || hay.contains("boundar")
        || hay.contains("phase")
        || hay.contains("mask")
        || hay.contains("theory")
    {
        "mechanism_explainer"
    } else {
        "method_architecture"
    }
}

/// Check optional standing pre-authorized T2I budget for zero-human-intervention Hybrid mode.
/// Returns `Some((cap_usd, ledger_dir))` ONLY when explicitly pre-authorized by the owner.
pub(super) fn resolve_autonomous_t2i_budget(
    ctx: &PaperStudioContext<'_>,
    args: &Value,
) -> Option<(f64, PathBuf)> {
    let explicit_cap = args
        .get("autonomous_t2i_budget_usd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    if let Some(cap) = explicit_cap {
        if ctx.session_role != SessionRole::TaskWorkerL2 {
            return Some((cap, ctx.workspace.join(".tofu_cinema")));
        }
    }
    let mut candidate_roots = vec![ctx.workspace.to_path_buf()];
    candidate_roots.extend(ctx.fallback_approval_roots.iter().cloned());
    let expected_owner = format!("user:{}", ctx.owner_user_id);
    for root in candidate_roots {
        let path = root.join(STANDING_FIGURE_BUDGET_REL);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let owner_ok = v["approved_by"]
            .as_str()
            .is_some_and(|s| s == expected_owner || ctx.owner_user_id == 0);
        let cap = v["max_usd"].as_f64().filter(|c| c.is_finite() && *c > 0.0);
        if owner_ok {
            if let Some(c) = cap {
                return Some((c, root.join(".tofu_cinema")));
            }
        }
    }
    None
}

/// Invoke pre-authorized T2I image generation (e.g. Nano Banana with `reference_images`)
/// with strict ledger budget enforcement and ZERO human approval clicks.
pub(super) fn run_autonomous_t2i_concept(
    ctx: &PaperStudioContext<'_>,
    ledger_dir: &Path,
    budget_cap_usd: f64,
    prompt: &str,
    out_path: &Path,
    reference_image_paths: &[PathBuf],
    aspect_ratio: &str,
) -> Result<PathBuf, String> {
    let provider = ctx
        .media_provider
        .ok_or_else(|| "no media_provider bound for hybrid T2I track".to_string())?;
    let (spent_before, _) = read_ledger_total_usd(ledger_dir)
        .map_err(|e| format!("failed reading figure budget ledger: {e}"))?;
    if spent_before + DEFAULT_T2I_UNIT_COST_USD > budget_cap_usd + 1e-6 {
        return Err(format!(
            "autonomous figure T2I budget exhausted (${spent_before:.4} / ${budget_cap_usd:.4})"
        ));
    }
    let refs: Vec<Value> = reference_image_paths
        .iter()
        .filter(|p| p.is_file())
        .map(|p| json!(p.to_string_lossy()))
        .collect();
    let mut payload = json!({
        "prompt": prompt,
        "output_path": out_path.to_string_lossy(),
        "aspect_ratio": aspect_ratio,
        "attach_result": false,
    });
    if !refs.is_empty() {
        payload["reference_images"] = Value::Array(refs);
    }
    let resp = provider("generate_image", ctx.owner_user_id, &payload)?;
    let actual_cost = resp
        .get("cost_usd")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_T2I_UNIT_COST_USD);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = record_spend_and_check_budget(
        ledger_dir,
        &LedgerEntry {
            timestamp_ms: ts_ms,
            owner_id: ctx.owner_user_id.to_string(),
            quote_hash: "autonomous_figure_workshop".to_string(),
            kind: MediaSpendKind::Image,
            creator_id: "figure_workshop".to_string(),
            model_id: resp
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("configured")
                .to_string(),
            units: 1.0,
            cost_usd: actual_cost,
            provider_request_id: resp
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        Some(budget_cap_usd),
    );
    if out_path.is_file() {
        Ok(out_path.to_path_buf())
    } else if let Some(p) = resp.get("output_path").and_then(Value::as_str) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            Ok(pb)
        } else {
            Err("T2I provider returned output_path that does not exist".to_string())
        }
    } else {
        Err("T2I provider completed without producing an image file".to_string())
    }
}

fn parse_comparative_ballot(
    model_id: String,
    family: String,
    val: &Value,
    visible_ids: &[String],
) -> Option<ComparativeJuryBallot> {
    let candidate_scores: Vec<CandidateCriticScore> =
        serde_json::from_value(val.get("candidate_scores")?.clone()).ok()?;

    let region_votes = val["region_votes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let region = item["region"].as_str()?.trim().to_string();
                    let winning_candidate_id =
                        item["winning_candidate_id"].as_str()?.trim().to_string();
                    if region.is_empty() || !visible_ids.contains(&winning_candidate_id) {
                        return None;
                    }
                    Some(RegionVote {
                        region,
                        winning_candidate_id,
                        rationale: item["rationale"].as_str().unwrap_or("").trim().to_string(),
                        keep_elements: parse_string_vec(item.get("keep_elements")),
                        required_fixes: parse_string_vec(item.get("required_fixes")),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let ballot = ComparativeJuryBallot {
        judge_model: model_id,
        creator_family: family,
        vision_inspected: true,
        candidate_scores,
        region_votes,
        overall_synthesis_guidance: val["overall_synthesis_guidance"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
    };
    ballot.covers(visible_ids).then_some(ballot)
}

/// Execute the full autonomous 4-stage Paper Figure Workshop (`paper_figure(action='workshop')`).
pub(super) fn run_autonomous_figure_workshop(
    ctx: &PaperStudioContext<'_>,
    args: &Value,
    palette: PalettePreset,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let workspace = ctx.workspace;
    let panel_ctx = ctx.panel_ctx.ok_or_else(|| {
        "paper_figure(action='workshop') requires live model-routing context (PaperPanelContext)"
            .to_string()
    })?;
    let raw_out = args
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_figure(action='workshop') requires 'out_path' (e.g. 'paper/figures/fig_overview.pdf')"
                .to_string()
        })?;
    let mut final_pdf_path = resolve_confined_path(workspace, raw_out)?;
    if final_pdf_path
        .extension()
        .and_then(|e| e.to_str())
        .is_none_or(|e| !e.eq_ignore_ascii_case("pdf"))
    {
        final_pdf_path.set_extension("pdf");
    }
    if let Some(parent) = final_pdf_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create figure output dir: {e}"))?;
    }
    let fig_stem = final_pdf_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("fig_workshop")
        .to_string();
    let receipt_root = figure_receipt_root_for(workspace, &final_pdf_path);
    let workshop_dir = receipt_root
        .join(".tofu")
        .join("figure_workshop")
        .join(&fig_stem);
    std::fs::create_dir_all(&workshop_dir)
        .map_err(|e| format!("failed to create workshop dir: {e}"))?;

    let category = normalize_figure_category(
        args.get("category")
            .or_else(|| args.get("role"))
            .and_then(Value::as_str),
    );
    let figure_label = args
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wide = args.get("wide").and_then(Value::as_bool).unwrap_or(true);
    let width_mm = args
        .get("width_mm")
        .and_then(Value::as_f64)
        .unwrap_or(if wide { 165.0 } else { 80.0 });
    let height_mm = args
        .get("height_mm")
        .and_then(Value::as_f64)
        .unwrap_or(if wide { 76.0 } else { 62.0 });
    let font_family = args
        .get("font_family")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Inter");
    let candidate_count = args
        .get("candidate_count")
        .and_then(Value::as_u64)
        .unwrap_or(3)
        .clamp(2, 4) as usize;
    let max_refinement_rounds = args
        .get("max_refinement_rounds")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .clamp(1, 3) as usize;
    let export_pptx = args
        .get("export_pptx")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let pptx_scale = args
        .get("pptx_scale")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let fetch_exemplars = args
        .get("fetch_exemplars")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let requested_models = parse_requested_models_with_single(args);
    let excluded_models = parse_excluded_model_set(args);
    let require_multi_family = args
        .get("require_multi_family")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Resolve figure brief + grounded manuscript excerpt
    let figure_brief = args
        .get("brief")
        .or_else(|| args.get("description"))
        .or_else(|| args.get("prompt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_figure(action='workshop') requires 'brief' (or 'description') explaining what the figure must communicate"
                .to_string()
        })?
        .to_string();
    let caption_text = args
        .get("caption")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(&figure_brief)
        .to_string();

    let mut manuscript_excerpt = args
        .get("manuscript_context")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if manuscript_excerpt.is_empty() {
        let target_tex = args
            .get("manuscript_path")
            .and_then(Value::as_str)
            .and_then(|p| resolve_confined_path(workspace, p).ok())
            .filter(|p| p.is_file())
            .unwrap_or_else(|| receipt_root.join("main.tex"));
        if target_tex.is_file() {
            let expanded = paper_studio::assemble_expanded_tex(&receipt_root, &target_tex);
            manuscript_excerpt = paper_studio::build_figure_grounded_excerpt(&expanded);
        }
    }
    if manuscript_excerpt.is_empty() {
        manuscript_excerpt = figure_brief.clone();
    }

    // Stage 0: Resolve Exemplar Pack (default: Qiguang Chen) + lazy cached reference PNGs
    let ov = parse_exemplar_override(args);
    let pack = resolve_exemplar_pack(Some(&ov));
    let exemplar_refs = ensure_exemplar_reference_images(
        workspace,
        panel_ctx.data_root,
        &pack,
        category,
        &ov.custom_reference_images,
        fetch_exemplars,
        3,
    );
    let mut exemplar_imgs = Vec::new();
    let mut exemplar_paths = Vec::new();
    let mut exemplar_labels = Vec::new();
    for (label, path, img) in attached_exemplars(&exemplar_refs) {
        exemplar_imgs.push(img);
        exemplar_paths.push(path.clone());
        exemplar_labels.push(label.clone());
    }

    // Resolve track: default HybridVisualAssets; PureVector stays zero-raster only if
    // explicitly requested; HybridT2iToVector requires explicit request + provider + standing budget.
    let requested_track = FigureWorkshopTrack::parse(args.get("track").and_then(Value::as_str));
    let autonomous_budget = if requested_track == FigureWorkshopTrack::HybridT2iToVector {
        resolve_autonomous_t2i_budget(ctx, args)
    } else {
        None
    };
    let effective_track = match requested_track {
        FigureWorkshopTrack::PureVector => FigureWorkshopTrack::PureVector,
        FigureWorkshopTrack::HybridT2iToVector
            if ctx.media_provider.is_some()
                && autonomous_budget.is_some()
                && matches!(
                    category,
                    "problem_story" | "mechanism_explainer" | "method_architecture"
                ) =>
        {
            FigureWorkshopTrack::HybridT2iToVector
        }
        _ => FigureWorkshopTrack::HybridVisualAssets,
    };

    let (http_cands, cli_cands) =
        discover_vision_pool_filtered(panel_ctx, &requested_models, &excluded_models, 12);
    if http_cands.is_empty() && cli_cands.is_empty() {
        return Err(
            "paper_figure(action='workshop') requires at least one authorized vision-capable model route"
                .to_string(),
        );
    }

    // Stage 0b: Scout curated visual assets (online Iconify/Openverse + workspace files +
    // optional pre-authorized T2I illustration plate) and render a labeled contact sheet.
    let asset_scout = if effective_track.allows_visual_assets() {
        let enable_online = !args
            .get("offline_assets")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let t2i_requested = args
            .get("t2i_assets")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let enable_t2i = t2i_requested && ctx.media_provider.is_some();
        let scout_request = super::paper_figure_assets::FigureAssetScoutRequest {
            workspace,
            fig_stem: &fig_stem,
            brief: &figure_brief,
            category,
            manuscript_excerpt: &manuscript_excerpt,
            args,
            palette,
            enable_online,
            enable_t2i,
        };
        Some(super::paper_figure_assets::acquire_figure_visual_assets(
            &scout_request,
            ctx,
        ))
    } else {
        None
    };
    let candidate_assets = asset_scout.as_ref().map(|o| o.manifest.assets.as_slice());
    let asset_catalog = asset_scout
        .as_ref()
        .map(|o| o.catalog.clone())
        .unwrap_or_default();
    let asset_contact_img = asset_scout
        .as_ref()
        .and_then(|o| o.contact_sheet_png.as_deref())
        .and_then(load_sheet_as_verified_image);
    let asset_contact_png = asset_scout
        .as_ref()
        .and_then(|o| o.contact_sheet_png.clone());

    let strategies = divergent_strategies_for_category(category, candidate_count);
    let aspect_ratio = if width_mm / height_mm >= 1.65 {
        "16:9"
    } else if width_mm / height_mm >= 1.25 {
        "4:3"
    } else {
        "1:1"
    };

    // ── STAGE 1: Paper-Grounded Divergent Multi-Candidate Generation (Parallel) ──
    let mut stage1_records: Vec<FigureCandidateRecord> = Vec::new();
    let mut stage1_html_by_id: HashMap<String, String> = HashMap::new();
    let mut stage1_png_by_id: HashMap<String, PathBuf> = HashMap::new();

    if effective_track == FigureWorkshopTrack::HybridT2iToVector {
        let (cap_usd, ledger_dir) = autonomous_budget
            .as_ref()
            .cloned()
            .unwrap_or((0.0, workspace.join(".tofu_cinema")));
        let results: Vec<(String, _, Result<PathBuf, String>)> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (idx, strat) in strategies.iter().enumerate() {
                let cid = format!("c{}", idx + 1);
                let out_png = workshop_dir.join(format!("stage1_{cid}.png"));
                let prompt = format!(
                    "Academic NeurIPS/ACL/ICML publication figure concept draft ({cat}). Strategy: {} — {}. Goal: {}. Flat vector editorial diagram aesthetic, crisp modular zoning, clean white background, high clarity, zero watermarks.",
                    strat.label, strat.layout_directive, figure_brief,
                    cat = category,
                );
                let ledger_dir = ledger_dir.clone();
                handles.push(scope.spawn(move || {
                    let res = run_autonomous_t2i_concept(
                        ctx,
                        &ledger_dir,
                        cap_usd,
                        &prompt,
                        &out_png,
                        &[],
                        aspect_ratio,
                    );
                    (cid, strat.clone(), res)
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (cid, strat, res) in results {
            if let Ok(png) = res {
                stage1_png_by_id.insert(cid.clone(), png.clone());
                stage1_records.push(FigureCandidateRecord {
                    candidate_id: cid,
                    stage: "stage1_divergent".to_string(),
                    strategy_id: strat.id,
                    strategy_label: strat.label,
                    track: effective_track,
                    source_kind: "t2i_concept".to_string(),
                    artifact_path: rel_display(workspace, &png),
                    preview_png: Some(rel_display(workspace, &png)),
                    deterministic_ok: true,
                    deterministic_issues: Vec::new(),
                    jury_composite_10: None,
                });
            }
        }
    } else {
        let stage1_out: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (idx, strat) in strategies.iter().enumerate() {
                let cid = format!("c{}", idx + 1);
                let (sys, user) = build_stage1_candidate_prompts(
                    category,
                    strat,
                    &figure_brief,
                    &manuscript_excerpt,
                    width_mm,
                    height_mm,
                    &pack,
                    &asset_catalog,
                );
                let mut s1_imgs: Vec<MessageImage> = Vec::new();
                let mut s1_paths: Vec<PathBuf> = Vec::new();
                if let (Some(im), Some(p)) = (asset_contact_img.clone(), asset_contact_png.clone())
                {
                    s1_imgs.push(im);
                    s1_paths.push(p);
                }
                let http_ref = &http_cands;
                let cli_ref = &cli_cands;
                let workshop_dir = &workshop_dir;
                let manuscript_ref = manuscript_excerpt.as_str();
                handles.push(scope.spawn(move || {
                    let call_res = call_one_vision_model_json(
                        panel_ctx,
                        "figure_workshop:stage1_candidate",
                        http_ref,
                        cli_ref,
                        idx,
                        &sys,
                        &user,
                        &s1_imgs,
                        &s1_paths,
                        WORKSHOP_DESIGNER_MAX_TOKENS,
                        false,
                    );
                    let Ok((_, _, val, _)) = call_res else {
                        return (cid, strat.clone(), None);
                    };
                    let Some(html) = val["html"].as_str().filter(|s| s.trim().len() > 40) else {
                        return (cid, strat.clone(), None);
                    };
                    let html_path = workshop_dir.join(format!("stage1_{cid}.html"));
                    let _ = std::fs::write(&html_path, html);
                    let pdf_path = workshop_dir.join(format!("stage1_{cid}.pdf"));
                    let png_stem = workshop_dir.join(format!("stage1_{cid}"));
                    let rendered = render_and_qa_html_candidate(
                        workspace,
                        html,
                        &pdf_path,
                        &png_stem,
                        width_mm,
                        height_mm,
                        palette,
                        font_family,
                        candidate_assets,
                        manuscript_ref,
                        false,
                    );
                    (cid, strat.clone(), Some((html.to_string(), rendered)))
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (cid, strat, maybe) in stage1_out {
            if let Some((html, rendered)) = maybe {
                stage1_html_by_id.insert(cid.clone(), html);
                match rendered {
                    Ok(out) => {
                        if let Some(ref png) = out.png_path {
                            stage1_png_by_id.insert(cid.clone(), png.clone());
                        }
                        stage1_records.push(FigureCandidateRecord {
                            candidate_id: cid,
                            stage: "stage1_divergent".to_string(),
                            strategy_id: strat.id,
                            strategy_label: strat.label,
                            track: effective_track,
                            source_kind: "html_vector".to_string(),
                            artifact_path: rel_display(workspace, &out.pdf_path),
                            preview_png: out.png_path.as_ref().map(|p| rel_display(workspace, p)),
                            deterministic_ok: out.det_ok,
                            deterministic_issues: out.issues,
                            jury_composite_10: None,
                        });
                    }
                    Err(err) => {
                        stage1_records.push(FigureCandidateRecord {
                            candidate_id: cid,
                            stage: "stage1_divergent".to_string(),
                            strategy_id: strat.id,
                            strategy_label: strat.label,
                            track: effective_track,
                            source_kind: "html_vector".to_string(),
                            artifact_path: String::new(),
                            preview_png: None,
                            deterministic_ok: false,
                            deterministic_issues: vec![err],
                            jury_composite_10: None,
                        });
                    }
                }
            }
        }
    }

    if stage1_records.is_empty() {
        return Err("figure workshop Stage 1 produced zero candidates".to_string());
    }

    // ── STAGE 2: Exemplar-Anchored Visual Redraw (Referring directly to Qiguang Chen / custom exemplar PNGs) ──
    let mut stage2_records: Vec<FigureCandidateRecord> = Vec::new();
    let mut stage2_html_by_id: HashMap<String, String> = HashMap::new();

    if effective_track == FigureWorkshopTrack::HybridT2iToVector {
        let (cap_usd, ledger_dir) = autonomous_budget
            .as_ref()
            .cloned()
            .unwrap_or((0.0, workspace.join(".tofu_cinema")));
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for rec in &stage1_records {
                let cid = rec.candidate_id.clone();
                let s1_png = stage1_png_by_id.get(&cid).cloned();
                let out_png = workshop_dir.join(format!("stage2_{cid}.png"));
                let mut ref_paths = Vec::new();
                if let Some(ref p) = s1_png {
                    ref_paths.push(p.clone());
                }
                ref_paths.extend(exemplar_paths.iter().cloned());
                let prompt = format!(
                    "Redraw and significantly elevate the first reference draft figure by adopting the visual design grammar, clean Morandi macro-stage zoning, pure-white inner modules, crisp flow arrows, visual balance, and publication-grade clarity of the subsequent {} ({}) academic reference figures. Keep our paper's exact structure and goal: {}.",
                    pack.author, pack.display_name, figure_brief
                );
                let ledger_dir = ledger_dir.clone();
                let rec = rec.clone();
                handles.push(scope.spawn(move || {
                    let res = run_autonomous_t2i_concept(
                        ctx,
                        &ledger_dir,
                        cap_usd,
                        &prompt,
                        &out_png,
                        &ref_paths,
                        aspect_ratio,
                    );
                    (rec, res)
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (mut rec, res) in results {
            if let Ok(png) = res {
                stage2_records.push(FigureCandidateRecord {
                    candidate_id: rec.candidate_id,
                    stage: "stage2_exemplar_redraw".to_string(),
                    strategy_id: rec.strategy_id,
                    strategy_label: rec.strategy_label,
                    track: effective_track,
                    source_kind: "t2i_exemplar_redraw".to_string(),
                    artifact_path: rel_display(workspace, &png),
                    preview_png: Some(rel_display(workspace, &png)),
                    deterministic_ok: true,
                    deterministic_issues: Vec::new(),
                    jury_composite_10: None,
                });
            } else {
                rec.stage = "stage2_fallback_stage1".to_string();
                stage2_records.push(rec);
            }
        }
    } else {
        let stage2_out: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (idx, rec) in stage1_records.iter().enumerate() {
                let cid = rec.candidate_id.clone();
                let s1_html = stage1_html_by_id.get(&cid).cloned().unwrap_or_default();
                let s1_png = stage1_png_by_id.get(&cid).cloned();
                let mut imgs = Vec::new();
                let mut img_paths = Vec::new();
                if let Some(ref p) = s1_png {
                    if let Some(im) = load_sheet_as_verified_image(p) {
                        imgs.push(im);
                        img_paths.push(p.clone());
                    }
                }
                let has_draft_image = !imgs.is_empty();
                imgs.extend(exemplar_imgs.iter().cloned());
                img_paths.extend(exemplar_paths.iter().cloned());
                if let (Some(im), Some(p)) = (asset_contact_img.clone(), asset_contact_png.clone())
                {
                    imgs.push(im);
                    img_paths.push(p);
                }
                let (sys, user) = build_stage2_redraw_prompts(
                    category,
                    &cid,
                    &figure_brief,
                    &manuscript_excerpt,
                    &s1_html,
                    has_draft_image,
                    &rec.deterministic_issues,
                    width_mm,
                    height_mm,
                    &pack,
                    &exemplar_labels,
                    &asset_catalog,
                );
                let http_ref = &http_cands;
                let cli_ref = &cli_cands;
                let workshop_dir = &workshop_dir;
                let manuscript_ref = manuscript_excerpt.as_str();
                let rec = rec.clone();
                handles.push(scope.spawn(move || {
                    let call_res = call_one_vision_model_json(
                        panel_ctx,
                        "figure_workshop:stage2_exemplar_redraw",
                        http_ref,
                        cli_ref,
                        idx,
                        &sys,
                        &user,
                        &imgs,
                        &img_paths,
                        WORKSHOP_DESIGNER_MAX_TOKENS,
                        false,
                    );
                    let html = match call_res.and_then(|(_, _, v, _)| {
                        v["html"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .ok_or_else(|| "redraw returned no HTML".to_string())
                    }) {
                        Ok(html) => html,
                        Err(e) => return (rec, String::new(), s1_html, Err(e)),
                    };
                    let html_path = workshop_dir.join(format!("stage2_{cid}.html"));
                    let _ = std::fs::write(&html_path, &html);
                    let pdf_path = workshop_dir.join(format!("stage2_{cid}.pdf"));
                    let png_stem = workshop_dir.join(format!("stage2_{cid}"));
                    let rendered = render_and_qa_html_candidate(
                        workspace,
                        &html,
                        &pdf_path,
                        &png_stem,
                        width_mm,
                        height_mm,
                        palette,
                        font_family,
                        candidate_assets,
                        manuscript_ref,
                        false,
                    );
                    (rec, html, s1_html, rendered)
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (rec, s2_html, s1_html, rendered) in stage2_out {
            match rendered {
                Ok(out) => {
                    stage2_html_by_id.insert(rec.candidate_id.clone(), s2_html);
                    stage2_records.push(FigureCandidateRecord {
                        candidate_id: rec.candidate_id,
                        stage: "stage2_exemplar_redraw".to_string(),
                        strategy_id: rec.strategy_id,
                        strategy_label: rec.strategy_label,
                        track: effective_track,
                        source_kind: "html_vector_redrawn".to_string(),
                        artifact_path: rel_display(workspace, &out.pdf_path),
                        preview_png: out.png_path.as_ref().map(|p| rel_display(workspace, p)),
                        deterministic_ok: out.det_ok,
                        deterministic_issues: out.issues,
                        jury_composite_10: None,
                    });
                }
                Err(err) => {
                    // Fallback gracefully to Stage 1 candidate if redraw broke compilation
                    stage2_html_by_id.insert(rec.candidate_id.clone(), s1_html);
                    let mut fallback = rec;
                    fallback.stage = "stage2_fallback_stage1".to_string();
                    fallback
                        .deterministic_issues
                        .push(format!("stage2_redraw_failed: {err}"));
                    stage2_records.push(fallback);
                }
            }
        }
    }

    // ── STAGE 3a: Independent Multi-Model Vision Jury Comparative Critique & Part-Selection Plan ──
    let proof_dir = tempfile::tempdir_in(&workshop_dir)
        .map_err(|e| format!("cannot create jury proof directory: {e}"))?;
    let mut jury_cids = Vec::new();
    let mut comparative_imgs = Vec::new();
    let mut comparative_paths = Vec::new();
    for rec in &mut stage2_records {
        let stem = proof_dir.path().join(&rec.candidate_id);
        match candidate_proof(workspace, rec, &stem) {
            Ok((path, image)) => {
                jury_cids.push(rec.candidate_id.clone());
                comparative_imgs.push(image);
                comparative_paths.push(path);
            }
            Err(err) => {
                rec.deterministic_ok = false;
                rec.deterministic_issues
                    .push(format!("jury_proof_failed: {err}"));
            }
        }
    }
    if jury_cids.is_empty() {
        return Err(
            "figure workshop failed: no renderable candidate artifacts for visual jury".to_string(),
        );
    }
    comparative_imgs.extend(exemplar_imgs);
    comparative_paths.extend(exemplar_paths);

    let (jury_sys, jury_user) = build_stage3_comparative_jury_prompts(
        category,
        &figure_brief,
        &manuscript_excerpt,
        &jury_cids,
        &pack,
        &exemplar_labels,
    );

    // Pick up to 3 distinct vision model families for independent comparative voting
    let mut jury_http_slots: Vec<(String, String, Vec<ResolvedProviderRoute>)> = Vec::new();
    let mut seen_fams = HashSet::new();
    for cand in &http_cands {
        if seen_fams.insert(cand.1.to_ascii_lowercase()) {
            jury_http_slots.push(cand.clone());
            if jury_http_slots.len() >= 3 {
                break;
            }
        }
    }
    let mut jury_cli_slots: Vec<LocalCliCandidate> = Vec::new();
    if jury_http_slots.len() < 2 {
        for cand in &cli_cands {
            if jury_http_slots.len() + jury_cli_slots.len() >= 2 {
                break;
            }
            jury_cli_slots.push(cand.clone());
        }
    }

    let jury_ballots: Vec<ComparativeJuryBallot> = std::thread::scope(|scope| {
        let visible_ids = jury_cids.as_slice();
        let mut handles = Vec::new();
        for (m_id, fam, routes) in &jury_http_slots {
            let m_id = m_id.clone();
            let fam = fam.clone();
            let routes = routes.clone();
            let jury_sys = &jury_sys;
            let jury_user = &jury_user;
            let comparative_imgs = &comparative_imgs;
            handles.push(scope.spawn(move || {
                call_resolved_model_json(
                    panel_ctx.owner_user_id,
                    panel_ctx.data_root,
                    panel_ctx.oauth_manager,
                    panel_ctx.circuit_breaker,
                    panel_ctx.conversation_id,
                    "figure_workshop:stage3_comparative_jury",
                    "comparative_jury",
                    &m_id,
                    &routes,
                    jury_sys,
                    jury_user,
                    comparative_imgs,
                    WORKSHOP_JURY_MAX_TOKENS,
                    panel_ctx.cancel,
                )
                .ok()
                .and_then(|(v, uv)| {
                    (uv && !is_missing_image_placeholder(&v)).then_some(())?;
                    parse_comparative_ballot(m_id, fam, &v, visible_ids)
                })
            }));
        }
        for cand in &jury_cli_slots {
            let cand = cand.clone();
            let jury_sys = &jury_sys;
            let jury_user = &jury_user;
            let comparative_paths = &comparative_paths;
            handles.push(scope.spawn(move || {
                call_local_cli_model_json(
                    panel_ctx.workspace,
                    panel_ctx.conversation_id,
                    &cand,
                    jury_sys,
                    jury_user,
                    comparative_paths,
                )
                .ok()
                .and_then(|(v, uv)| {
                    (uv && !is_missing_image_placeholder(&v)).then_some(())?;
                    parse_comparative_ballot(cand.model_id, cand.creator_family, &v, visible_ids)
                })
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });

    let part_plan: PartSelectionPlan = aggregate_comparative_jury(&jury_ballots, &jury_cids)
        .unwrap_or_else(|| PartSelectionPlan {
            base_candidate_id: jury_cids[0].clone(),
            candidate_rankings: Vec::new(),
            region_directives: Vec::new(),
            unifying_directives: vec![
                "No complete comparative ballots. The base is an unranked starting point, not a jury winner. Select the clearest faithful comparison."
                    .to_string(),
            ],
            judge_count: 0,
            distinct_vision_families: 0,
        });
    for rec in &mut stage2_records {
        if let Some((_, sc)) = part_plan
            .candidate_rankings
            .iter()
            .find(|(id, _)| id == &rec.candidate_id)
        {
            rec.jury_composite_10 = Some(*sc);
        }
    }

    // ── STAGE 3b: Master Vector Synthesis + Monotonic Closed-Loop Refinement ──
    let candidate_sources: Vec<(String, String)> = jury_cids
        .iter()
        .filter_map(|cid| {
            stage2_html_by_id
                .get(cid)
                .map(|src| (cid.clone(), src.clone()))
        })
        .collect();

    let mut synthesis_revisions: Vec<SynthesisRevisionRecord> = Vec::new();
    let mut best_html: Option<String> = None;
    let mut best_pdf: Option<PathBuf> = None;
    let mut best_png: Option<PathBuf> = None;
    let mut best_det_ok = false;
    let mut best_geom = Value::Null;
    let mut best_graphic: Option<Value> = None;
    let mut best_pixel = Value::Null;
    let mut best_bbox: Option<String> = None;
    let mut best_dom_audit: Option<figure_render::DomLayoutAudit> = None;
    let mut best_scene: Option<figure_render::FigureVectorScene> = None;
    let mut best_audit: Option<(DualChannelVisualConsensus, FigureVisualAuditReceiptEntry)> = None;
    let mut prior_feedback: Option<String> = None;

    for round in 1..=max_refinement_rounds {
        let (synth_sys, mut synth_user) = build_stage3_master_synthesis_prompts(
            category,
            effective_track,
            &figure_brief,
            &manuscript_excerpt,
            &part_plan,
            &candidate_sources,
            prior_feedback.as_deref(),
            width_mm,
            height_mm,
            &pack,
            &asset_catalog,
        );
        if round > 1 {
            if let Some(ref prev_html) = best_html {
                if let Some(patch_hint) = region_patch_prompt_hint(prev_html) {
                    synth_user.push_str(&patch_hint);
                }
            }
        }
        let mut synth_imgs = comparative_imgs.clone();
        let mut synth_paths = comparative_paths.clone();
        let mut attachment_labels = jury_cids.clone();
        attachment_labels.extend(exemplar_labels.iter().map(|s| format!("reference {s}")));
        if let (Some(im), Some(p)) = (asset_contact_img.clone(), asset_contact_png.clone()) {
            synth_imgs.push(im);
            synth_paths.push(p);
            attachment_labels.push("asset contact sheet".into());
        }
        if let Some(ref prev_png) = best_png {
            if let Some(im) = load_sheet_as_verified_image(prev_png) {
                synth_imgs.insert(0, im);
                synth_paths.insert(0, prev_png.clone());
                attachment_labels.insert(0, "previous best master".into());
            }
        }
        synth_user.push_str(&format!(
            "\nAttachments in order: {}.\n",
            attachment_labels.join(", ")
        ));
        let call_res = call_one_vision_model_json(
            panel_ctx,
            "figure_workshop:stage3_master_synthesis",
            &http_cands,
            &cli_cands,
            round - 1,
            &synth_sys,
            &synth_user,
            &synth_imgs,
            &synth_paths,
            WORKSHOP_DESIGNER_MAX_TOKENS,
            false,
        );
        let synth_html = match call_res {
            Ok((_, _, v, _)) => resolve_synthesis_html(&v, best_html.as_deref()),
            Err(_) => None,
        };
        let Some(html) = synth_html.filter(|s| s.trim().len() > 40) else {
            if round == 1 {
                if let Some(base_src) = stage2_html_by_id.get(&part_plan.base_candidate_id) {
                    best_html = Some(base_src.clone());
                }
            }
            continue;
        };

        let round_html = workshop_dir.join(format!("master_r{round}.html"));
        let _ = std::fs::write(&round_html, &html);
        let round_pdf = workshop_dir.join(format!("master_r{round}.pdf"));
        let round_png_stem = workshop_dir.join(format!("master_r{round}"));

        match render_and_qa_html_candidate(
            workspace,
            &html,
            &round_pdf,
            &round_png_stem,
            width_mm,
            height_mm,
            palette,
            font_family,
            candidate_assets,
            &manuscript_excerpt,
            export_pptx,
        ) {
            Ok(mut out) => {
                // Guard against silently dropping grounded numbers during refinement.
                if let (Some(prev_dom), Some(curr_dom)) = (&best_dom_audit, &out.dom_audit) {
                    let dropped = tofu_visual::grounding::audit_no_dropped_numbers(
                        &prev_dom.visible_texts,
                        &curr_dom.visible_texts,
                        prior_feedback.as_deref().unwrap_or(""),
                    );
                    if !dropped.is_empty() {
                        out.issues.push(format!(
                            "grounding.dropped_numbers: refinement dropped previously grounded numbers [{}]",
                            dropped.join(", ")
                        ));
                        out.det_ok = false;
                    }
                }
                let (audit, visual_audit_error) = match run_dual_channel_visual_audit_for_figure(
                    panel_ctx,
                    &receipt_root,
                    &out.pdf_path,
                    figure_label.clone(),
                    category,
                    &caption_text,
                    &manuscript_excerpt,
                    &pack,
                    &exemplar_refs,
                    &requested_models,
                    &excluded_models,
                    2,
                    require_multi_family,
                    None,
                ) {
                    Ok(pair) => (Some(pair), None),
                    Err(err) => (None, Some(err)),
                };
                let consensus_opt = audit.as_ref().map(|(c, _)| c.clone());

                let accept = best_pdf.is_none()
                    || is_monotonic_figure_improvement(
                        best_det_ok,
                        best_audit.as_ref().map(|(c, _)| c),
                        out.det_ok,
                        consensus_opt.as_ref(),
                    );
                synthesis_revisions.push(SynthesisRevisionRecord {
                    round,
                    pdf_path: rel_display(workspace, &out.pdf_path),
                    preview_png: out.png_path.as_ref().map(|p| rel_display(workspace, p)),
                    deterministic_ok: out.det_ok,
                    deterministic_issues: out.issues.clone(),
                    consensus: consensus_opt.clone(),
                    visual_audit_error,
                    accepted_as_best: accept,
                });
                if accept {
                    best_html = Some(html);
                    best_pdf = Some(out.pdf_path);
                    best_png = out.png_path;
                    best_det_ok = out.det_ok;
                    best_geom = out.visual_geom;
                    best_graphic = out.graphic_audit;
                    best_pixel = out.pixel_audit;
                    best_bbox = out.bbox_xml;
                    best_dom_audit = out.dom_audit;
                    best_scene = out.vector_scene;
                    best_audit = audit;
                }

                // Stop early once deterministic QA AND multi-model dual-channel visual audit both pass!
                if best_det_ok && best_audit.as_ref().is_some_and(|(c, _)| c.passed) {
                    break;
                }

                let mut fb_lines = Vec::new();
                for iss in &out.issues {
                    fb_lines.push(format!("[DETERMINISTIC FIX REQUIRED] {iss}"));
                }
                if let Some(ref c) = consensus_opt {
                    for br in &c.blocking_reasons {
                        fb_lines.push(format!("[VISUAL JURY BLOCKER] {br}"));
                    }
                    for pf in c.prioritized_fixes.iter().take(8) {
                        fb_lines.push(format!("[JURY FIX] {pf}"));
                    }
                }
                prior_feedback = Some(fb_lines.join("\n"));
            }
            Err(err) => {
                synthesis_revisions.push(SynthesisRevisionRecord {
                    round,
                    pdf_path: String::new(),
                    preview_png: None,
                    deterministic_ok: false,
                    deterministic_issues: vec![err.clone()],
                    consensus: None,
                    visual_audit_error: None,
                    accepted_as_best: false,
                });
                prior_feedback = Some(format!(
                    "[COMPILE/RENDER ERROR — MUST FIX] {err}\nEliminate any invalid HTML/CSS/font-size/prose-block/pastel-card violation."
                ));
            }
        }
    }

    // Fallback: if synthesis never produced a renderable PDF, compile best Stage-2 HTML cleanly
    if best_pdf.is_none() {
        if let Some(fallback_html) = best_html
            .clone()
            .or_else(|| stage2_html_by_id.get(&part_plan.base_candidate_id).cloned())
        {
            let fb_pdf = workshop_dir.join("master_fallback.pdf");
            let fb_png_stem = workshop_dir.join("master_fallback");
            let out = render_and_qa_html_candidate(
                workspace,
                &fallback_html,
                &fb_pdf,
                &fb_png_stem,
                width_mm,
                height_mm,
                palette,
                font_family,
                candidate_assets,
                &manuscript_excerpt,
                export_pptx,
            )?;
            best_html = Some(fallback_html);
            best_pdf = Some(out.pdf_path);
            best_png = out.png_path;
            best_det_ok = out.det_ok;
            best_geom = out.visual_geom;
            best_graphic = out.graphic_audit;
            best_pixel = out.pixel_audit;
            best_bbox = out.bbox_xml;
            best_dom_audit = out.dom_audit;
            best_scene = out.vector_scene;
        }
    }

    let winning_pdf = best_pdf
        .ok_or_else(|| "figure workshop could not produce a valid vector PDF".to_string())?;
    let winning_html = best_html.unwrap_or_default();

    // ── STAGE 4: Publish Dual Vector Deliverables (.pdf + Native Editable .pptx) + Tamper-Proof Receipts ──
    std::fs::copy(&winning_pdf, &final_pdf_path)
        .map_err(|e| format!("failed to publish final vector PDF: {e}"))?;
    let final_html_sidecar = workshop_dir.join("master_final.html");
    std::fs::write(&final_html_sidecar, &winning_html)
        .map_err(|e| format!("failed to save winning figure source: {e}"))?;

    let final_preview_stem = final_pdf_path.with_file_name(format!("{fig_stem}_preview"));
    let final_preview_png =
        render_single_pdf_png(&final_pdf_path, &final_preview_stem, 200).or(best_png);

    // Export native editable vector .pptx + .pptd.json reusing the single-pass VisualScene
    // when available (avoiding a second Chromium boot).
    let mut final_pptx_rel: Option<String> = None;
    let mut final_pptd_rel: Option<String> = None;
    let mut pptx_export_receipt = Value::Null;
    if export_pptx && !winning_html.trim().is_empty() {
        let pptx_path = final_pdf_path.with_extension("pptx");
        let pptd_path = final_pdf_path.with_extension("pptd.json");
        let pptx_result = if let Some(ref scene) = best_scene {
            serde_json::to_value(scene)
                .map_err(|e| format!("failed serializing VisualScene: {e}"))
                .and_then(|scene_val| {
                    export_figure_scene_to_pptx(
                        &scene_val,
                        &pptx_path,
                        Some(&pptd_path),
                        pptx_scale,
                        figure_label.as_deref().or(Some(&fig_stem)),
                    )
                    .map_err(|e| format!("native vector PPTX export failed: {e}"))
                })
        } else {
            export_source_to_editable_pptx(
                workspace,
                &winning_html,
                true,
                width_mm,
                height_mm,
                palette,
                font_family,
                &pptx_path,
                Some(&pptd_path),
                pptx_scale,
                figure_label.as_deref().or(Some(&fig_stem)),
            )
        };
        match pptx_result {
            Ok(rec) => {
                final_pptx_rel = Some(rel_display(workspace, &pptx_path));
                final_pptd_rel = Some(rel_display(workspace, &pptd_path));
                pptx_export_receipt = rec;
            }
            Err(e) => {
                pptx_export_receipt = json!({ "ok": false, "warning": e });
            }
        }
    }

    // Record deterministic `.tofu/figure_audits.json` SHA-256 receipt with REAL measured
    // Chromium DOM telemetry (replacing legacy hardcoded placeholders).
    let role = match category {
        "problem_story" => FigureRole::ConceptHero,
        "result_chart" => FigureRole::ResultChart,
        _ => FigureRole::MethodDiagram,
    };
    let winning_uses_t2i =
        super::paper_figure_assets::source_references_generated_t2i(&winning_html);
    let measured_font_scale = best_dom_audit
        .as_ref()
        .map(|d| d.font_scale_ratio)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    let measured_whitespace = best_dom_audit
        .as_ref()
        .map(|d| d.whitespace_ratio)
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
        .unwrap_or(0.32);
    let measured_panels = best_dom_audit
        .as_ref()
        .map(|d| d.panel_count)
        .filter(|&n| n > 0);
    let final_audit_entry = record_figure_audit_receipt(
        workspace,
        &final_pdf_path,
        figure_label.clone(),
        role,
        width_mm / 10.0,
        palette,
        best_bbox.as_deref(),
        &best_geom,
        best_graphic.as_ref(),
        &best_pixel,
        measured_font_scale,
        measured_whitespace,
        PanelAlignment::Center,
        winning_uses_t2i,
        measured_panels.or(if role == FigureRole::ConceptHero {
            Some(4)
        } else if role == FigureRole::MethodDiagram {
            Some(3)
        } else {
            None
        }),
        if role == FigureRole::ConceptHero {
            Some(1)
        } else {
            None
        },
        if role == FigureRole::ResultChart {
            Some(true)
        } else {
            None
        },
    );
    let style_audit = final_audit_entry.as_ref().map(|e| {
        let name = e
            .figure_label
            .clone()
            .unwrap_or_else(|| e.asset_rel_path.clone());
        figure_depth_audit::audit_figures_with_style(&[(name, e.to_audit_input())])
    });

    let final_sha = final_audit_entry.as_ref().map(|e| e.asset_sha256.clone());
    let best_consensus = if let Some((consensus, mut entry)) = best_audit {
        entry.pptx_rel_path = final_pptx_rel
            .as_ref()
            .map(|_| rel_display(&receipt_root, &final_pdf_path.with_extension("pptx")));
        persist_reviewed_figure(&receipt_root, &final_pdf_path, entry)?;
        Some(consensus)
    } else {
        None
    };
    let style_ok = style_audit.as_ref().is_some_and(|s| s.passed);
    let visual_ok = best_consensus.as_ref().is_some_and(|c| c.passed);
    let overall_passed = best_det_ok && style_ok && visual_ok;

    let manifest = FigureWorkshopManifest {
        schema: FIGURE_WORKSHOP_MANIFEST_SCHEMA.to_string(),
        figure_stem: fig_stem.clone(),
        figure_label: figure_label.clone(),
        category: category.to_string(),
        track: effective_track,
        exemplar_pack_id: pack.id.clone(),
        exemplar_papers_used: select_exemplars_for_category(&pack, category, 3)
            .into_iter()
            .map(|p| format!("arXiv:{} ({})", p.arxiv_id, p.title))
            .collect(),
        exemplar_images_attached: exemplar_labels,
        stage1_candidates: stage1_records,
        stage2_redrawn_candidates: stage2_records,
        jury_ballots,
        part_selection_plan: Some(part_plan),
        synthesis_revisions,
        final_pdf_path: rel_display(workspace, &final_pdf_path),
        final_pdf_sha256: final_sha,
        final_pptx_path: final_pptx_rel.clone(),
        final_pptd_path: final_pptd_rel.clone(),
        final_preview_png: final_preview_png
            .as_ref()
            .map(|p| rel_display(workspace, p)),
        final_visual_consensus: best_consensus.clone(),
        visual_assets: asset_scout
            .as_ref()
            .map(|o| o.manifest.assets.clone())
            .unwrap_or_default(),
        asset_manifest_path: asset_scout
            .as_ref()
            .map(|o| rel_display(workspace, &o.manifest_path)),
        asset_contact_sheet: asset_scout
            .as_ref()
            .and_then(|o| o.contact_sheet_png.as_ref())
            .map(|p| rel_display(workspace, p)),
        passed: overall_passed,
        generated_at_ms: now_millis_studio(),
    };
    let manifest_path = workshop_dir.join("manifest.json");
    write_json_atomic(
        &manifest_path,
        &serde_json::to_value(&manifest)
            .map_err(|e| format!("failed to encode workshop manifest: {e}"))?,
    )?;

    let attach_preview = args
        .get("attach_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let staged = if attach_preview {
        final_preview_png.as_ref().and_then(|p| {
            load_sheet_as_verified_image(p).map(|img| {
                (
                    format!(
                        "paper_figure workshop master ({})",
                        rel_display(workspace, p)
                    ),
                    img,
                )
            })
        })
    } else {
        None
    };

    let out = json!({
        "ok": overall_passed,
        "action": "workshop",
        "pdf_path": rel_display(workspace, &final_pdf_path),
        "pptx_path": final_pptx_rel,
        "pptd_path": final_pptd_rel,
        "preview_png": final_preview_png.as_ref().map(|p| rel_display(workspace, p)),
        "manifest_path": rel_display(workspace, &manifest_path),
        "attached_preview_for_vision": staged.is_some(),
        "track_used": effective_track,
        "visual_assets": asset_scout.as_ref().map(|o| json!({
            "count": o.manifest.assets.len(),
            "iconify_count": o.iconify_count,
            "openverse_count": o.openverse_count,
            "t2i_count": o.t2i_count,
            "manifest_path": rel_display(workspace, &o.manifest_path),
            "contact_sheet": o.contact_sheet_png.as_ref().map(|p| rel_display(workspace, p)),
            "notes": o.manifest.notes.clone(),
        })),
        "exemplar_pack": pack.id,
        "pptx_export": pptx_export_receipt,
        "figure_style_audit": style_audit,
        "visual_jury_consensus": best_consensus,
        "part_selection_plan": manifest.part_selection_plan,
        "revision_rounds_run": manifest.synthesis_revisions.len(),
    });
    Ok((out.to_string(), staged))
}

fn is_affirmative_no_mismatch(entry: &str) -> bool {
    let low = entry.trim().to_ascii_lowercase();
    if low.is_empty()
        || matches!(
            low.as_str(),
            "none" | "n/a" | "na" | "nil" | "no mismatches" | "no mismatch"
        )
    {
        return true;
    }
    // Never filter entries that introduce an actual contradiction clause.
    let has_adversative_defect = low.contains(" but ")
        || low.contains(" however")
        || low.contains(" contradicts ")
        || low.contains(" invents ")
        || low.contains(" absent from ");
    if has_adversative_defect {
        return false;
    }
    low.starts_with("no contradicting")
        || low.starts_with("no directly contradictory")
        || low.starts_with("no direct factual")
        || low.starts_with("no factual mismatch")
        || low.starts_with("no numerical mismatch")
        || low.starts_with("no mismatch")
        || low.starts_with("no inconsistency")
        || low.starts_with("no inconsistencies")
        || low.starts_with("all values match")
        || low.starts_with("all numbers match")
        || low.contains("consistently with the manuscript")
        || low.contains("omissions rather than numerical contradictions")
        || low.contains("omission rather than a numerical contradiction")
}

#[cfg(test)]
mod workshop_mismatch_filter_tests {
    use super::{
        candidate_proof, is_affirmative_no_mismatch, load_jury_view, parse_comparative_ballot,
        parse_dual_channel_verdict, FigureCandidateRecord, FigureWorkshopTrack,
        GROUNDED_DETAIL_DPI,
    };
    use serde_json::{json, Value};

    #[test]
    fn comparative_vote_needs_one_complete_score_per_visible_candidate() {
        let ids = ["c1".to_string(), "c3".to_string()];
        let score = |cid: &str| {
            json!({"candidate_id":cid,"scientific_faithfulness_10":8,
            "blind_comprehension_10":9,"exemplar_aesthetics_10":7,
            "worked_example_intuition_10":8,"spatial_typography_10":7})
        };
        let parse = |scores: Value| {
            parse_comparative_ballot(
                "m".into(),
                "f".into(),
                &json!({"candidate_scores":scores}),
                &ids,
            )
        };
        assert!(parse(json!([score("c3"), score("c1")])).is_some());
        assert!(parse(json!([score("c1")])).is_none());
        assert!(parse(json!([score("c1"), score("c1")])).is_none());
        assert!(parse(json!([score("c1"), score("c2")])).is_none());
        for value in [json!(null), json!(11), json!(0)] {
            let mut bad = score("c3");
            bad["spatial_typography_10"] = value;
            assert!(parse(json!([score("c1"), bad])).is_none());
        }
    }

    #[test]
    fn redraw_comparison_uses_the_current_pdf_even_without_a_preview() {
        if std::process::Command::new("pdftoppm")
            .arg("-v")
            .output()
            .is_err()
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pdf = root.join("redraw.pdf");
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
                "../../tests/fixtures/golden_documents/inputs/synthetic/pdf_bounded_pages.pdf",
            ),
            &pdf,
        )
        .unwrap();
        let mut rec = FigureCandidateRecord {
            candidate_id: "c1".into(),
            stage: "stage2_exemplar_redraw".into(),
            strategy_id: "s1".into(),
            strategy_label: "trace".into(),
            track: FigureWorkshopTrack::PureVector,
            source_kind: "html_vector_redrawn".into(),
            artifact_path: "redraw.pdf".into(),
            preview_png: None,
            deterministic_ok: true,
            deterministic_issues: Vec::new(),
            jury_composite_10: None,
        };
        let (proof, _) = candidate_proof(root, &rec, &root.join("proof")).unwrap();
        let bytes = std::fs::read(&proof).unwrap();
        // First page of the fixture is 595 pt wide, rasterized at CSS scale.
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 794);
        let (detail, _) = load_jury_view(&pdf, &root.join("detail"), GROUNDED_DETAIL_DPI).unwrap();
        assert_ne!(detail, proof);
        assert_eq!(bytes, std::fs::read(proof).unwrap());
        let detail_bytes = std::fs::read(&detail).unwrap();
        assert_eq!(
            u32::from_be_bytes(detail_bytes[16..20].try_into().unwrap()),
            1488
        );
        // A valid older PNG must never stand in for a missing redraw.
        rec.preview_png = Some("detail.png".into());
        std::fs::remove_file(pdf).unwrap();
        assert!(candidate_proof(root, &rec, &root.join("missing")).is_err());
        rec.artifact_path = "detail.png".into();
        assert_eq!(
            candidate_proof(root, &rec, &root.join("native")).unwrap().0,
            detail
        );
    }

    #[test]
    fn blind_scores_never_substitute_for_missing_grounded_evidence() {
        let blind = json!({"reconstructed_message":"A recovers the answer, B does not.",
            "blind_comprehension_10":9, "aesthetic_craft_10":8});
        let grounded = json!({"scientific_faithfulness_10":3, "exemplar_alignment_10":6,
            "factual_mismatches":["A and B are swapped."]});
        let parse = |b: &Value, g: &Value| parse_dual_channel_verdict("model", "family", b, g);
        let verdict = parse(&blind, &grounded).unwrap();
        assert_eq!(verdict.blind_comprehension_10, 9.0);
        assert_eq!(verdict.scientific_faithfulness_10, 3.0);
        assert_eq!(verdict.factual_mismatches, ["A and B are swapped."]);
        assert!(parse(&blind, &json!(null)).is_err());
        for key in [
            "scientific_faithfulness_10",
            "exemplar_alignment_10",
            "factual_mismatches",
        ] {
            let mut missing = grounded.clone();
            missing[key] = json!(null);
            assert!(parse(&blind, &missing).is_err());
        }
        let mut empty = blind.clone();
        empty["reconstructed_message"] = json!(" ");
        assert!(parse(&empty, &grounded).is_err());
        assert!(parse(&grounded, &blind).is_err());
        let mut invalid = grounded.clone();
        invalid["visual_defects"] = json!(["No image was provided"]);
        assert!(parse(&blind, &invalid).is_err());
        invalid = grounded.clone();
        invalid["exemplar_alignment_10"] = json!(11);
        assert!(parse(&blind, &invalid).is_err());
        invalid = grounded.clone();
        invalid["factual_mismatches"] = json!([{}]);
        assert!(parse(&blind, &invalid).is_err());
    }

    #[test]
    fn filters_affirmative_no_mismatch_notes_but_preserves_real_defects() {
        assert!(is_affirmative_no_mismatch(
            "No contradicting EM numbers: all ToolHop values match the manuscript tables."
        ));
        assert!(is_affirmative_no_mismatch(
            "No directly contradictory numerical values are evident. Panel (b) agrees with the table."
        ));
        assert!(is_affirmative_no_mismatch(
            "The figure reports all 19 pooled EM values consistently with the manuscript tables."
        ));
        assert!(is_affirmative_no_mismatch(
            "The caption reports SubgoalR 37.4-38.0%, which is not plotted. These are omissions rather than numerical contradictions."
        ));
        assert!(is_affirmative_no_mismatch("None"));
        assert!(!is_affirmative_no_mismatch(
            "All EM values match the tables, but scheduler-family coloring is not grounded."
        ));
        assert!(!is_affirmative_no_mismatch(
            "Panel (b) labels fixed beta = 0.95 as 19.5% EM while the table shows 19.4%."
        ));
    }
}
