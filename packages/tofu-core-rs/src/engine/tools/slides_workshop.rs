//! Autonomous Multi-Candidate Slide Deck Workshop (`slides_workshop`) &
//! Upgraded Deterministic + Dual-Channel Multi-Model Visual QA (`slides_qa`).
//!
//! Shares the exact same multi-model vision pool (`visual_runtime`), single-pass
//! Chromium CDP layout QA + deterministic auto-repair (`deck_composer::visual_qa`),
//! `ExactDecimal` numeric grounding (`tofu_visual::grounding`), machine-readable
//! exemplar packs (`contracts/slide_exemplar_pack_v1.json`), and Dual-Channel
//! Visual Jury consensus engine (`tofu_visual::jury`) as `paper_figure_workshop`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use tofu_media_studio::slides::deck_composer::{
    export_deck_with_sidecar, inspect_deck_manifest, load_sidecar_deck, patch_deck_from_payload,
    plan_slide_deck, run_deck_cdp_layout_qa_and_repair,
};
use tofu_media_studio::slides::pptx_qa::inspect_pptx_package;
use tofu_media_studio::slides::review_context::build_review_context;
use tofu_visual::exemplars::{
    format_slide_exemplar_guide, resolve_slide_exemplar_pack, slide_visual_jury_bars,
};
use tofu_visual::jury::{
    build_slide_dual_channel_prompts, is_monotonic_visual_improvement, VisualConsensus,
    VisualJuryPolicy,
};

use crate::engine::types::MessageImage;

use super::media_studio_tools::attach_deck_contact_sheet_if_possible;
use super::paper_panel::{parse_string_vec, PaperPanelContext};
use super::visual_runtime::{
    call_one_vision_model_json, discover_vision_pool, run_shared_dual_channel_visual_jury,
    VISUAL_JURY_MAX_TOKENS,
};

const SLIDES_WORKSHOP_AUTHOR_MAX_TOKENS: u64 = 16_384;

fn extract_page_texts(page: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(elements) = page.get("elements").and_then(Value::as_array) {
        for el in elements {
            if let Some(txt) = el.get("text").and_then(Value::as_str) {
                let t = txt.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            } else if let Some(txt) = el
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                let t = txt.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

/// Deterministic zero-LLM `slides_qa` inspection: combines OOXML `pptx_qa`,
/// editable sidecar manifest, `review_context` projection, AND single-pass
/// Chromium CDP `layout_qa` (read-only: WCAG 2.1 contrast, ink collision,
/// CJK phrase-break, SVG arrow CTM, real whitespace ratio, and optional
/// `ExactDecimal` numeric provenance grounding).
pub(crate) fn run_slides_qa_deterministic(payload: &Value) -> Result<Value, String> {
    if let Some(pptx_path) = payload
        .get("pptx_path")
        .or_else(|| payload.get("path"))
        .and_then(Value::as_str)
    {
        let expected = payload
            .get("expected_pages")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let mut qa = inspect_pptx_package(pptx_path, expected);
        let path_ref = Path::new(pptx_path);

        let skip_layout_qa = payload
            .get("skip_layout_qa")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_evidence = payload
            .get("source_evidence")
            .or_else(|| payload.get("material"))
            .and_then(Value::as_str);

        let layout_qa = if skip_layout_qa {
            json!({
                "active": false,
                "ok": true,
                "skipped_reason": "skip_layout_qa",
                "pages_measured": 0,
                "total_findings": 0,
                "auto_repaired_pages": [],
                "pages": [],
            })
        } else if let Ok((_pptx, sidecar_p, mut deck)) = load_sidecar_deck(path_ref) {
            let root = deck["root"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    sidecar_p
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            // Read-only QA: `auto_repair = false` so Leads/reviewers never mutate workspace files.
            run_deck_cdp_layout_qa_and_repair(&mut deck, &root, false, source_evidence)
        } else {
            json!({
                "active": false,
                "ok": true,
                "skipped_reason": "no_editable_sidecar",
                "pages_measured": 0,
                "total_findings": 0,
                "auto_repaired_pages": [],
                "pages": [],
            })
        };

        if let Ok(manifest) = inspect_deck_manifest(path_ref) {
            let page_index = payload
                .get("page")
                .and_then(Value::as_i64)
                .filter(|&p| p >= 1)
                .map(|p| p - 1);
            let request_hint = payload
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or("Inspect slide deck quality and fidelity");
            let page_texts = page_index.and_then(|idx| {
                manifest
                    .get("pages")
                    .and_then(Value::as_array)
                    .and_then(|pages| pages.get(idx as usize))
                    .map(extract_page_texts)
            });
            let review_ctx_str = build_review_context(
                &manifest,
                page_index,
                request_hint,
                None,
                page_texts.as_deref(),
            );
            let review_ctx: Value =
                serde_json::from_str(&review_ctx_str).unwrap_or_else(|_| json!(review_ctx_str));
            if let Some(obj) = qa.as_object_mut() {
                obj.insert("path".into(), json!(pptx_path));
                obj.insert("pptx_path".into(), json!(pptx_path));
                obj.insert("editable".into(), manifest["editable"].clone());
                obj.insert("theme_preset".into(), manifest["theme_preset"].clone());
                obj.insert("theme_colors".into(), manifest["theme_colors"].clone());
                obj.insert("review_context".into(), review_ctx);
                if let Some(pages) = manifest.get("pages").and_then(Value::as_array) {
                    let outline: Vec<Value> = pages
                        .iter()
                        .map(|p| {
                            json!({
                                "page": p["page"],
                                "title": p["title"],
                                "layout": p["layout"],
                                "element_count": p["elements"].as_array().map(Vec::len).unwrap_or(0),
                                "has_notes": p["notes"].as_str().is_some_and(|s| !s.trim().is_empty()),
                            })
                        })
                        .collect();
                    obj.insert("pages_outline".into(), Value::Array(outline));
                }
            }
        }
        if let Some(obj) = qa.as_object_mut() {
            obj.insert("layout_qa".into(), layout_qa);
        }
        Ok(qa)
    } else if let Some(page) = payload.get("page") {
        let width = payload.get("width").and_then(Value::as_i64).unwrap_or(1280);
        let height = payload.get("height").and_then(Value::as_i64).unwrap_or(720);
        let findings = tofu_media_studio::slides::author::validate_page_data(
            payload.get("title").and_then(Value::as_str).unwrap_or(""),
            [width, height],
            payload.get("theme").unwrap_or(&Value::Null),
            payload.get("root").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("page_path")
                .and_then(Value::as_str)
                .unwrap_or("slide-1.yaml"),
            page,
            payload.get("brief"),
            payload.get("lang").and_then(Value::as_str).unwrap_or("en"),
        );
        let review_ctx = payload.get("outline").map(|outline| {
            let s = build_review_context(
                outline,
                Some(0),
                payload.get("request").and_then(Value::as_str).unwrap_or(""),
                None,
                None,
            );
            serde_json::from_str::<Value>(&s).unwrap_or_else(|_| json!(s))
        });
        Ok(json!({
            "ok": findings.is_empty(),
            "findings": findings,
            "review_context": review_ctx,
        }))
    } else {
        Err("slides_qa requires pptx_path/path or page".into())
    }
}

fn resolve_workspace_path(workspace: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".into());
    }
    let candidate = Path::new(trimmed);
    let abs = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    };
    let clean_ws = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    // Reject obvious parent-traversal escapes outside workspace for relative paths.
    if !candidate.is_absolute()
        && candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!("path '{trimmed}' must stay inside workspace"));
    }
    if candidate.is_absolute() && !abs.starts_with(&clean_ws) && !abs.starts_with(workspace) {
        return Err(format!(
            "absolute path '{trimmed}' is outside active workspace"
        ));
    }
    Ok(abs)
}

fn sanitize_stem(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "deck".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn persist_slide_visual_audit(
    workspace: &Path,
    deck_path: &Path,
    exemplar_id: &str,
    consensus: &VisualConsensus,
    layout_qa: &Value,
) -> Option<PathBuf> {
    let tofu_dir = workspace.join(".tofu");
    std::fs::create_dir_all(&tofu_dir).ok()?;
    let audit_file = tofu_dir.join("slides_visual_audits.json");
    let mut root: Map<String, Value> = std::fs::read_to_string(&audit_file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let key = deck_path
        .strip_prefix(workspace)
        .unwrap_or(deck_path)
        .to_string_lossy()
        .into_owned();
    root.insert(
        key,
        json!({
            "schema": "tofu.slides.visual_audit/v1",
            "exemplar_pack": exemplar_id,
            "consensus": consensus,
            "layout_qa_ok": layout_qa["ok"].as_bool().unwrap_or(true),
            "layout_findings": layout_qa["total_findings"].as_u64().unwrap_or(0),
        }),
    );
    let bytes = serde_json::to_vec_pretty(&Value::Object(root)).ok()?;
    std::fs::write(&audit_file, bytes).ok()?;
    Some(audit_file)
}

/// Read-only `slides_qa(..., visual_audit=true)`: runs deterministic OOXML + CDP
/// layout QA AND convenes the independent multi-model Dual-Channel Visual Jury
/// over the rendered slide contact sheet.
pub(crate) fn run_slides_visual_audit(
    ctx: &PaperPanelContext<'_>,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let raw_path = args
        .get("pptx_path")
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .ok_or_else(|| "slides_qa(visual_audit=true) requires 'path' or 'pptx_path'".to_string())?;
    let abs_pptx = resolve_workspace_path(ctx.workspace, raw_path)?;

    let mut normalized = args.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.insert("path".into(), json!(abs_pptx.to_string_lossy()));
        obj.insert("pptx_path".into(), json!(abs_pptx.to_string_lossy()));
    }
    let mut qa = run_slides_qa_deterministic(&normalized)?;

    let (sheet_path, caption, img) = attach_deck_contact_sheet_if_possible(&abs_pptx, true)
        .ok_or_else(|| {
            format!(
                "slides_qa(visual_audit=true) could not render contact sheet for '{}'",
                abs_pptx.display()
            )
        })?;
    let sheet_pb = PathBuf::from(&sheet_path);

    let exemplar = resolve_slide_exemplar_pack(
        args.get("exemplar_pack").and_then(Value::as_str),
        args.get("scenario")
            .or_else(|| args.get("audience"))
            .and_then(Value::as_str),
    );
    let bars = slide_visual_jury_bars();
    let policy = VisualJuryPolicy::for_slides(bars.min_independent_vision_families >= 2);

    let deck_title = qa["title"]
        .as_str()
        .or_else(|| args.get("title").and_then(Value::as_str))
        .unwrap_or("Presentation Deck");
    let brief = args
        .get("brief")
        .or_else(|| args.get("request"))
        .and_then(Value::as_str)
        .unwrap_or(deck_title);
    let source_evidence = args
        .get("source_evidence")
        .or_else(|| args.get("material"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let requested_models = parse_string_vec(args.get("models"));
    let jury_size = args
        .get("jury_size")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(bars.min_independent_vision_families.max(2));
    let page_focus = args
        .get("page")
        .and_then(Value::as_u64)
        .filter(|&p| p >= 1)
        .map(|p| p as usize);
    let combined_evidence = if source_evidence.trim().is_empty() {
        brief.to_string()
    } else {
        format!("Brief: {brief}\n\nAuthoritative Source Evidence:\n{source_evidence}")
    };

    let (blind_prompts, grounded_prompts) =
        build_slide_dual_channel_prompts(deck_title, &combined_evidence, &exemplar, page_focus);
    let imgs = vec![img.clone()];
    let paths = vec![sheet_pb];

    let consensus = run_shared_dual_channel_visual_jury(
        ctx,
        "slides_visual_audit",
        &blind_prompts,
        &grounded_prompts,
        &imgs,
        &paths,
        &imgs,
        &paths,
        &requested_models,
        jury_size,
        &policy,
    )?;

    let audit_file = persist_slide_visual_audit(
        ctx.workspace,
        &abs_pptx,
        &exemplar.id,
        &consensus,
        &qa["layout_qa"],
    );

    if let Some(obj) = qa.as_object_mut() {
        obj.insert("contact_sheet".into(), json!(sheet_path));
        obj.insert("attached_sheet_for_vision".into(), json!(true));
        obj.insert("exemplar_pack".into(), json!(exemplar.id));
        obj.insert("visual_jury".into(), json!(consensus));
        if let Some(af) = audit_file {
            obj.insert("visual_audit_path".into(), json!(af.to_string_lossy()));
        }
        let prev_ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let lqa_ok = obj
            .get("layout_qa")
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        obj.insert("ok".into(), json!(prev_ok && lqa_ok && consensus.passed));
    }

    Ok((qa.to_string(), Some((caption, img))))
}

struct CompiledDeckCandidate {
    label: String,
    author_model: String,
    deck_spec: Value,
    receipt: Value,
    det_findings: usize,
    grounding_ok: bool,
    sheet_path: Option<PathBuf>,
    sheet_img: Option<(String, MessageImage)>,
    consensus: Option<VisualConsensus>,
}

fn count_det_findings(receipt: &Value) -> (usize, bool) {
    let lqa_n = receipt["layout_qa"]["total_findings"].as_u64().unwrap_or(0) as usize;
    let val_n = receipt["validation_findings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p["findings"].as_array().map(Vec::len))
                .sum::<usize>()
        })
        .unwrap_or(0);
    let qa_penalty = usize::from(receipt["pptx_qa"]["ok"].as_bool() == Some(false)) * 10;
    let grounding_ok = receipt["layout_qa"]["numeric_grounding"]["passed"]
        .as_bool()
        .unwrap_or(true);
    let grounding_penalty = usize::from(!grounding_ok) * 5;
    (lqa_n + val_n + qa_penalty + grounding_penalty, grounding_ok)
}

fn compile_candidate_deck(
    spec: &Value,
    out_pptx: &Path,
    workspace: &Path,
    default_title: &str,
    default_theme: &str,
    size_str: &str,
    source_evidence: &str,
) -> Result<
    (
        Value,
        usize,
        bool,
        Option<PathBuf>,
        Option<(String, MessageImage)>,
    ),
    String,
> {
    let slides = spec
        .get("slides")
        .or_else(|| spec.get("pages"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "candidate JSON missing non-empty 'slides' array".to_string())?;
    let title = spec["title"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_title);
    let theme_preset = spec["theme_preset"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_theme);

    let mut payload = json!({
        "out_path": out_pptx.to_string_lossy(),
        "root": workspace.to_string_lossy(),
        "title": title,
        "theme_preset": theme_preset,
        "size": size_str,
        "slides": slides,
        "auto_repair": true,
    });
    if !source_evidence.trim().is_empty() {
        payload["source_evidence"] = json!(source_evidence);
    }
    let receipt = export_deck_with_sidecar(&payload).map_err(|e| e.to_string())?;
    let (det_findings, grounding_ok) = count_det_findings(&receipt);
    let sheet = attach_deck_contact_sheet_if_possible(out_pptx, true);
    let (sheet_path, sheet_img) = match sheet {
        Some((p, cap, img)) => (Some(PathBuf::from(p)), Some((cap, img))),
        None => (None, None),
    };
    Ok((receipt, det_findings, grounding_ok, sheet_path, sheet_img))
}

fn candidate_author_prompt(
    topic: &str,
    brief: &str,
    page_count: i64,
    recommended_theme: &str,
    plan_json: &Value,
    exemplar_guide: &str,
    figure_paths: &[String],
    source_evidence: &str,
    style_angle: &str,
) -> (String, String) {
    let system = "You are a Principal Presentation Art Director and Visual Systems Architect.\n\
        Respond with ONE strict JSON object only (no markdown fences, no commentary) matching:\n\
        {\"title\": string, \"theme_preset\": string, \"design_rationale\": string, \"slides\": [ ... ]}\n\
        Each slide object MUST use one of these supported semantic layouts:\n\
        cover | section | agenda | kpi_grid | two_column | chart_insight | table_summary | comparison | timeline | process | quote | code_demo | html_diagram | figure_embed | content | closing.\n\
        Key authoring capabilities:\n\
        - Conclusion-first headlines (<= 16 words / <= 24 CJK chars) + generous breathing room.\n\
        - Inline Computer Modern math `{{MATH:<latex>}}` and 300+ flat duotone icons `{{ICON:<name>:<#hex>:<px>}}` work in all text and html_diagram blocks.\n\
        - Use `html_diagram` (with clean `html` + `data-region=\"stage_1\"` blocks + inline SVG arrows + `<table>`) for flagship architecture/mechanism diagrams — compiled into 100% native editable OOXML primitives.\n\
        - If `figure_paths` are supplied below, embed them directly with `layout: \"figure_embed\", figure_path: \"...\"`.\n\
        - EVERY number/percentage MUST come verbatim from source evidence (never fabricate metrics).\n\
        - Include concise speaker `notes` on every slide."
        .to_string();

    let fig_block = if figure_paths.is_empty() {
        String::new()
    } else {
        format!(
            "\n=== PAPER FIGURES AVAILABLE FOR LOSSLESS `figure_embed` ===\n{}\n",
            figure_paths.join("\n")
        )
    };
    let evidence_block = if source_evidence.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n=== AUTHORITATIVE SOURCE EVIDENCE (ground every metric here) ===\n{}\n",
            source_evidence.chars().take(8000).collect::<String>()
        )
    };
    let user = format!(
        "Topic: {topic}\n\
         Target Slide Count: {page_count}\n\
         Recommended Theme Preset: {recommended_theme}\n\
         Creative Direction: {style_angle}\n\
         Brief: {brief}\n\n\
         {exemplar_guide}\n\
         Planner Arc & Theme Presets:\n{}\n\
         {fig_block}{evidence_block}\n\
         Return strict JSON with `title`, `theme_preset`, `design_rationale`, and `slides` (length {page_count}).",
        serde_json::to_string_pretty(&json!({
            "recommended_arc": plan_json["recommended_arc"],
            "material_cards": plan_json["material_cards"],
        }))
        .unwrap_or_default()
    );
    (system, user)
}

fn refinement_prompt(
    topic: &str,
    brief: &str,
    exemplar_guide: &str,
    current_spec: &Value,
    det_receipt: &Value,
    consensus: &VisualConsensus,
    source_evidence: &str,
) -> (String, String) {
    let system = "You are a Senior Presentation Craft Editor performing a targeted monotonic refinement pass.\n\
        Inspect the attached slide contact sheet PNG, deterministic Chromium layout findings, and Dual-Channel Visual Jury critiques.\n\
        Respond with ONE strict JSON object only:\n\
        - PREFERRED (surgical, preserves passing slides): {\"refinement_summary\": string, \"replace_slides\": [{\"page\": 1-based int, \"slide\": { ... }}], \"patch_ops\": [{\"page\": 1-based int, \"ops\": [...], \"notes\": optional string}]}\n\
        - OR (only if theme or arc needs holistic overhaul): {\"refinement_summary\": string, \"title\": string, \"theme_preset\": string, \"slides\": [ ... ]}\n\
        Fix EVERY reported overlap, contrast issue, ungrounded number, crowded wall-of-text, or weak diagram without breaking passing slides."
        .to_string();

    let all_defects: Vec<String> = consensus
        .judges
        .iter()
        .flat_map(|j| j.visual_defects.iter().cloned())
        .collect();
    let all_fixes: Vec<String> = consensus
        .judges
        .iter()
        .flat_map(|j| j.actionable_fixes.iter().cloned())
        .collect();
    let mismatches: Vec<String> = consensus
        .judges
        .iter()
        .flat_map(|j| j.factual_mismatches.iter().cloned())
        .collect();

    let user = format!(
        "Topic: {topic}\nBrief: {brief}\n\n\
         {exemplar_guide}\n\
         === DETERMINISTIC CHROMIUM LAYOUT QA & GROUNDING ===\n{}\n\n\
         === DUAL-CHANNEL VISUAL JURY SCORES & DEFECTS ===\n\
         Scores: blind={:.1}/10, craft={:.1}/10, faithfulness={:.1}/10, exemplar={:.1}/10 (passed={})\n\
         Failure reasons: {:?}\n\
         Factual mismatches: {:?}\n\
         Visual defects: {:?}\n\
         Actionable fixes: {:?}\n\n\
         === CURRENT DECK SPEC ===\n{}\n\n\
         === SOURCE EVIDENCE ===\n{}\n\
         Return strict JSON surgical `replace_slides`/`patch_ops` (or updated `slides`).",
        serde_json::to_string_pretty(&json!({
            "layout_qa_ok": det_receipt["layout_qa"]["ok"],
            "total_findings": det_receipt["layout_qa"]["total_findings"],
            "numeric_grounding": det_receipt["layout_qa"]["numeric_grounding"],
            "pages": det_receipt["layout_qa"]["pages"],
        }))
        .unwrap_or_default(),
        consensus.mean_blind_comprehension_10,
        consensus.mean_aesthetic_craft_10,
        consensus.mean_faithfulness_10,
        consensus.mean_exemplar_alignment_10,
        consensus.passed,
        consensus.blocking_reasons,
        mismatches,
        all_defects,
        all_fixes,
        serde_json::to_string(current_spec).unwrap_or_default(),
        source_evidence.chars().take(6000).collect::<String>(),
    );
    (system, user)
}

/// Execute the full autonomous 4-stage Slide Deck Workshop (`slides_workshop`):
/// Stage 0: Exemplar pack + `slides_plan` creative normalization
/// Stage 1: Divergent K-candidate generation + single-pass CDP `layout_qa` & zero-LLM auto-repair
/// Stage 2: Independent Multi-Model Dual-Channel Visual Jury evaluation & winner selection
/// Stage 3: Monotonic surgical refinement loop (`replace_slides` / `patch_ops`)
/// Stage 4: Atomic editable `.pptx` + `.pptd.json` publication + audit manifests.
pub(crate) fn run_slides_workshop(
    ctx: &PaperPanelContext<'_>,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let raw_out = args
        .get("out_path")
        .or_else(|| args.get("pptx_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "slides_workshop requires 'out_path' ending in '.pptx' (e.g. 'slides/talk.pptx')"
                .to_string()
        })?;
    let abs_out = resolve_workspace_path(ctx.workspace, raw_out)?;
    if let Some(parent) = abs_out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed creating output directory: {e}"))?;
    }

    let topic = args
        .get("topic")
        .or_else(|| args.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "slides_workshop requires 'topic' (or 'title')".to_string())?;
    let brief = args
        .get("brief")
        .or_else(|| args.get("description"))
        .and_then(Value::as_str)
        .unwrap_or(topic);
    let source_evidence = args
        .get("source_evidence")
        .or_else(|| args.get("material"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let size_str = args.get("size").and_then(Value::as_str).unwrap_or("16:9");
    let figure_paths = parse_string_vec(args.get("figure_paths"));
    let requested_models = parse_string_vec(args.get("models"));

    // Stage 0: Resolve exemplar pack + normalized creative plan.
    let plan = plan_slide_deck(&json!({
        "topic": topic,
        "page_count": args.get("page_count").or_else(|| args.get("pages")),
        "size": size_str,
        "material": source_evidence,
        "scenario": args.get("scenario").or_else(|| args.get("audience")),
        "exemplar_pack": args.get("exemplar_pack"),
        "theme_preset": args.get("theme_preset").or_else(|| args.get("theme")),
    }))
    .map_err(|e| format!("slides_workshop planning failed: {e}"))?;

    let page_count = plan["page_count"].as_i64().unwrap_or(8);
    let recommended_theme = plan["recommended_theme"]
        .as_str()
        .unwrap_or("editorial_ink")
        .to_string();
    let exemplar = resolve_slide_exemplar_pack(
        args.get("exemplar_pack").and_then(Value::as_str),
        args.get("scenario")
            .or_else(|| args.get("audience"))
            .and_then(Value::as_str),
    );
    let exemplar_guide = format_slide_exemplar_guide(&exemplar);
    let bars = slide_visual_jury_bars();
    let jury_policy = VisualJuryPolicy::for_slides(bars.min_independent_vision_families >= 2);

    let candidate_count = args
        .get("candidates")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 3))
        .unwrap_or(2);
    let max_rounds = args
        .get("max_refinement_rounds")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(0, 3))
        .unwrap_or(2);
    let jury_size = args
        .get("jury_size")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(bars.min_independent_vision_families.max(2));

    let (http_cands, cli_cands) =
        discover_vision_pool(ctx, &requested_models, candidate_count.max(3) * 3);
    if http_cands.is_empty() && cli_cands.is_empty() {
        return Err(
            "slides_workshop requires at least one authorized vision-capable model route"
                .to_string(),
        );
    }

    let stem = sanitize_stem(
        abs_out
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("deck"),
    );
    let work_dir = ctx
        .workspace
        .join(".tofu")
        .join("slides_workshop")
        .join(&stem);
    std::fs::create_dir_all(&work_dir).map_err(|e| format!("failed creating workshop dir: {e}"))?;

    let style_angles = [
        "Editorial typographic clarity: crisp conclusion-first headlines, structured data charts/tables, and one flagship `html_diagram` explaining core architecture.",
        "High-contrast keynote storytelling: bold visual anchor per slide, strong comparative/KPI visual contrast, inline `{{ICON:...}}` cues, and concise 15-second scannable points.",
        "Technical systems blueprint: crisp multi-stage `html_diagram` pipelines with `data-region` blocks, authentic `{{MATH:...}}` equations, and compact benchmark tables.",
    ];

    // Stage 1: Parallel divergent K-candidate generation + single-pass CDP layout QA & auto-repair.
    let raw_results: Vec<Result<CompiledDeckCandidate, String>> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 0..candidate_count {
            let label = format!("cand_{}", idx + 1);
            let angle = style_angles[idx % style_angles.len()];
            let (sys, usr) = candidate_author_prompt(
                topic,
                brief,
                page_count,
                &recommended_theme,
                &plan,
                &exemplar_guide,
                &figure_paths,
                source_evidence,
                angle,
            );
            let cand_pptx = work_dir.join(format!("{label}.pptx"));
            let http_ref = &http_cands;
            let cli_ref = &cli_cands;
            let ws_ref = ctx.workspace;
            let rec_theme = recommended_theme.as_str();
            handles.push(scope.spawn(move || {
                let (model_id, _fam, spec, _vis) = call_one_vision_model_json(
                    ctx,
                    "slides_workshop_author",
                    &label,
                    http_ref,
                    cli_ref,
                    idx,
                    &sys,
                    &usr,
                    &[],
                    &[],
                    SLIDES_WORKSHOP_AUTHOR_MAX_TOKENS,
                    false,
                )?;
                let (receipt, det_findings, grounding_ok, sheet_path, sheet_img) =
                    compile_candidate_deck(
                        &spec,
                        &cand_pptx,
                        ws_ref,
                        topic,
                        rec_theme,
                        size_str,
                        source_evidence,
                    )?;
                Ok(CompiledDeckCandidate {
                    label,
                    author_model: model_id,
                    deck_spec: spec,
                    receipt,
                    det_findings,
                    grounding_ok,
                    sheet_path,
                    sheet_img,
                    consensus: None,
                })
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("candidate author thread panicked".to_string()))
            })
            .collect()
    });

    let mut candidates = Vec::new();
    let mut cand_errors = Vec::new();
    for res in raw_results {
        match res {
            Ok(c) => candidates.push(c),
            Err(e) => cand_errors.push(e),
        }
    }
    if candidates.is_empty() {
        return Err(format!(
            "slides_workshop failed: zero candidates compiled ({})",
            cand_errors.join(" | ")
        ));
    }

    // Stage 2: Independent Multi-Model Dual-Channel Visual Jury across compiled candidates.
    let combined_evidence = if source_evidence.trim().is_empty() {
        brief.to_string()
    } else {
        format!("Brief: {brief}\n\nAuthoritative Source Evidence:\n{source_evidence}")
    };
    let (blind_prompts, grounded_prompts) =
        build_slide_dual_channel_prompts(topic, &combined_evidence, &exemplar, None);
    for cand in &mut candidates {
        if ctx.cancel.is_cancelled() {
            break;
        }
        if let (Some(ref sp), Some((_, ref img))) = (&cand.sheet_path, &cand.sheet_img) {
            let imgs = vec![img.clone()];
            let paths = vec![sp.clone()];
            if let Ok(cons) = run_shared_dual_channel_visual_jury(
                ctx,
                &format!("slides_workshop_jury:{}", cand.label),
                &blind_prompts,
                &grounded_prompts,
                &imgs,
                &paths,
                &imgs,
                &paths,
                &requested_models,
                jury_size,
                &jury_policy,
            ) {
                cand.consensus = Some(cons);
            }
        }
    }

    // Select strongest candidate (preferring zero deterministic errors + highest visual jury score).
    let mut best_idx = 0usize;
    for i in 1..candidates.len() {
        let a = &candidates[best_idx];
        let b = &candidates[i];
        let b_better = if a.consensus.is_some() || b.consensus.is_some() {
            is_monotonic_visual_improvement(
                a.det_findings == 0 && a.grounding_ok,
                a.consensus.as_ref(),
                b.det_findings == 0 && b.grounding_ok,
                b.consensus.as_ref(),
            )
        } else {
            b.det_findings < a.det_findings
        };
        if b_better {
            best_idx = i;
        }
    }
    let mut best = candidates.swap_remove(best_idx);

    // Stage 3: Monotonic surgical refinement loop.
    let mut refinement_history: Vec<Value> = Vec::new();
    for round in 1..=max_rounds {
        if ctx.cancel.is_cancelled() {
            break;
        }
        let already_passing = best.det_findings == 0
            && best.grounding_ok
            && best.consensus.as_ref().is_some_and(|c| c.passed);
        if already_passing {
            break;
        }
        let Some(ref cur_cons) = best.consensus else {
            break;
        };
        let (Some(ref cur_sp), Some((_, ref cur_img))) = (&best.sheet_path, &best.sheet_img) else {
            break;
        };
        let (r_sys, r_usr) = refinement_prompt(
            topic,
            brief,
            &exemplar_guide,
            &best.deck_spec,
            &best.receipt,
            cur_cons,
            source_evidence,
        );
        let Ok((ref_model, _fam, patch_resp, _vis)) = call_one_vision_model_json(
            ctx,
            "slides_workshop_refine",
            &format!("round_{round}"),
            &http_cands,
            &cli_cands,
            round,
            &r_sys,
            &r_usr,
            std::slice::from_ref(cur_img),
            std::slice::from_ref(cur_sp),
            SLIDES_WORKSHOP_AUTHOR_MAX_TOKENS,
            true,
        ) else {
            break;
        };

        let mut next_spec = best.deck_spec.clone();
        let mut applied_surgical = false;
        if let Some(replacements) = patch_resp
            .get("replace_slides")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            if let Some(slides_arr) = next_spec.get_mut("slides").and_then(Value::as_array_mut) {
                for item in replacements {
                    if let (Some(p1), Some(slide_obj)) = (
                        item.get("page").and_then(Value::as_u64),
                        item.get("slide").filter(|v| v.is_object()),
                    ) {
                        let idx0 = p1.saturating_sub(1) as usize;
                        if idx0 < slides_arr.len() {
                            slides_arr[idx0] = slide_obj.clone();
                            applied_surgical = true;
                        }
                    }
                }
            }
        } else if patch_resp
            .get("slides")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            next_spec = patch_resp.clone();
        }

        let round_pptx = work_dir.join(format!("round_{round}.pptx"));
        let compiled = compile_candidate_deck(
            &next_spec,
            &round_pptx,
            ctx.workspace,
            topic,
            &recommended_theme,
            size_str,
            source_evidence,
        );
        let Ok((mut r_receipt, mut r_det, mut r_ground, mut r_sp, mut r_img)) = compiled else {
            refinement_history.push(json!({
                "round": round,
                "model": ref_model,
                "adopted": false,
                "reason": "compile_failed",
            }));
            continue;
        };

        // Also apply optional element-level deterministic `patch_ops` onto the round PPTX.
        if let Some(patch_ops) = patch_resp
            .get("patch_ops")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            for p_op in patch_ops {
                if let Some(mut p_obj) = p_op.as_object().cloned() {
                    p_obj.insert("path".into(), json!(round_pptx.to_string_lossy()));
                    if patch_deck_from_payload(&Value::Object(p_obj)).is_ok() {
                        applied_surgical = true;
                    }
                }
            }
            if let Ok(re_qa) = run_slides_qa_deterministic(&json!({
                "path": round_pptx.to_string_lossy(),
                "source_evidence": source_evidence,
            })) {
                r_receipt["layout_qa"] = re_qa["layout_qa"].clone();
                let (d, g) = count_det_findings(&r_receipt);
                r_det = d;
                r_ground = g;
            }
            if let Some((p, cap, img)) = attach_deck_contact_sheet_if_possible(&round_pptx, true) {
                r_sp = Some(PathBuf::from(p));
                r_img = Some((cap, img));
            }
        }

        let next_cons = match (&r_sp, &r_img) {
            (Some(ref sp), Some((_, ref img))) => run_shared_dual_channel_visual_jury(
                ctx,
                &format!("slides_workshop_jury:round_{round}"),
                &blind_prompts,
                &grounded_prompts,
                std::slice::from_ref(img),
                std::slice::from_ref(sp),
                std::slice::from_ref(img),
                std::slice::from_ref(sp),
                &requested_models,
                jury_size,
                &jury_policy,
            )
            .ok(),
            _ => None,
        };

        let adopted = match next_cons {
            Some(ref nc) => is_monotonic_visual_improvement(
                best.det_findings == 0 && best.grounding_ok,
                Some(cur_cons),
                r_det == 0 && r_ground,
                Some(nc),
            ),
            None => r_det < best.det_findings,
        };

        refinement_history.push(json!({
            "round": round,
            "model": ref_model,
            "surgical": applied_surgical,
            "adopted": adopted,
            "det_findings": r_det,
            "visual_jury_passed": next_cons.as_ref().map(|c| c.passed),
            "summary": patch_resp["refinement_summary"].as_str().unwrap_or(""),
        }));

        if adopted {
            best = CompiledDeckCandidate {
                label: format!("round_{round}"),
                author_model: ref_model,
                deck_spec: next_spec,
                receipt: r_receipt,
                det_findings: r_det,
                grounding_ok: r_ground,
                sheet_path: r_sp,
                sheet_img: r_img,
                consensus: next_cons,
            };
        }
    }

    // Stage 4: Publish winning deck atomically to `out_path` (+ sidecar + history + audit manifest).
    let (mut final_receipt, _, _, final_sp, final_img) = compile_candidate_deck(
        &best.deck_spec,
        &abs_out,
        ctx.workspace,
        topic,
        &recommended_theme,
        size_str,
        source_evidence,
    )?;

    let audit_file = best.consensus.as_ref().and_then(|cons| {
        persist_slide_visual_audit(
            ctx.workspace,
            &abs_out,
            &exemplar.id,
            cons,
            &final_receipt["layout_qa"],
        )
    });

    let manifest_path = work_dir.join("manifest.json");
    let manifest_doc = json!({
        "schema": "tofu.slides.workshop_manifest/v1",
        "topic": topic,
        "out_path": abs_out.to_string_lossy(),
        "exemplar_pack": exemplar.id,
        "winning_stage": best.label,
        "winning_author_model": best.author_model,
        "candidates_generated": candidate_count,
        "refinement_history": refinement_history,
        "visual_jury": best.consensus,
        "layout_qa_ok": final_receipt["layout_qa"]["ok"],
        "det_findings": best.det_findings,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&manifest_doc) {
        let _ = std::fs::write(&manifest_path, bytes);
    }

    if let Some(obj) = final_receipt.as_object_mut() {
        obj.insert(
            "workshop_manifest".into(),
            json!(manifest_path.to_string_lossy()),
        );
        obj.insert("exemplar_pack".into(), json!(exemplar.id));
        obj.insert("winning_stage".into(), json!(best.label));
        obj.insert("winning_author_model".into(), json!(best.author_model));
        obj.insert("refinement_history".into(), json!(refinement_history));
        if let Some(ref cons) = best.consensus {
            obj.insert("visual_jury".into(), json!(cons));
        }
        if let Some(ref af) = audit_file {
            obj.insert("visual_audit_path".into(), json!(af.to_string_lossy()));
        }
        if let Some(ref sp) = final_sp {
            obj.insert("contact_sheet".into(), json!(sp.to_string_lossy()));
            obj.insert("attached_sheet_for_vision".into(), json!(true));
        }
        let jury_ok = best.consensus.as_ref().is_none_or(|c| c.passed);
        let prev_ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(true);
        obj.insert(
            "ok".into(),
            json!(prev_ok && best.det_findings == 0 && jury_ok),
        );
    }

    let _ = VISUAL_JURY_MAX_TOKENS;
    Ok((final_receipt.to_string(), final_img))
}

/// Shared helper invoked by `ToolExecutor` after MediaStudio slide tool calls to
/// auto-attach rendered slide contact sheets for vision inspection.
pub(crate) fn attach_slide_sheet_for_receipt(
    workspace: &Path,
    resolved_op: &str,
    args: &Value,
    parsed: &mut Value,
) -> Option<(String, MessageImage)> {
    let default_attach = matches!(
        resolved_op,
        "slides_render" | "slides_create" | "produce_slides" | "slides_qa" | "slides_inspect"
    );
    let want_sheet = args
        .get("attach_sheet")
        .or_else(|| args.get("render_contact_sheet"))
        .and_then(Value::as_bool)
        .unwrap_or(default_attach);
    if !want_sheet {
        return None;
    }
    let pptx_path = parsed
        .get("pptx_path")
        .or_else(|| parsed.get("out_path"))
        .or_else(|| parsed.get("path"))
        .or_else(|| args.get("pptx_path"))
        .or_else(|| args.get("out_path"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(|raw| {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                workspace.join(p)
            }
        })?;
    let (sheet_path, caption, img) = attach_deck_contact_sheet_if_possible(&pptx_path, true)?;
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("contact_sheet".into(), json!(sheet_path));
        obj.insert("sheet_path".into(), json!(sheet_path));
        obj.insert("attached_sheet_for_vision".into(), json!(true));
    }
    Some((caption, img))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-slides-workshop-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn slides_qa_deterministic_runs_cdp_layout_qa_and_numeric_grounding_read_only() {
        let dir = temp_dir("det-qa");
        let pptx = dir.join("brief.pptx");
        let export = export_deck_with_sidecar(&json!({
            "out_path": pptx.to_string_lossy(),
            "root": dir.to_string_lossy(),
            "title": "Unified Architecture Review",
            "theme_preset": "editorial_ink",
            "slides": [
                {
                    "layout": "cover",
                    "title": "Unified Visual Pipeline",
                    "subtitle": "Single-Pass CDP for Papers and Slides"
                },
                {
                    "layout": "kpi_grid",
                    "title": "Measured Efficiency Gains",
                    "metrics": [
                        {"value": "67.5%", "label": "Fewer Chromium Boots", "support": "Single-pass CDP"},
                        {"value": "99.9%", "label": "Hallucinated Stat", "support": "Not in source"}
                    ]
                }
            ]
        }))
        .expect("export deck");
        assert_eq!(export["ok"], true);

        let qa = run_slides_qa_deterministic(&json!({
            "path": pptx.to_string_lossy(),
            "source_evidence": "Single-pass CDP reduced Chromium boots by 67.5% across all decks."
        }))
        .expect("slides_qa deterministic");

        assert_eq!(qa["pptx_qa"].is_null(), true, "top-level is pptx_qa fields");
        assert_eq!(qa["slides"], 2);
        assert!(qa.get("layout_qa").is_some(), "must attach layout_qa");
        if qa["layout_qa"]["active"] == true {
            assert_eq!(qa["layout_qa"]["pages_measured"], 2);
            assert_eq!(
                qa["layout_qa"]["numeric_grounding"]["passed"], false,
                "must catch ungrounded 99.9%"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_workspace_path_rejects_parent_traversal_escape() {
        let dir = temp_dir("ws-escape");
        assert!(resolve_workspace_path(&dir, "../outside.pptx").is_err());
        let ok = resolve_workspace_path(&dir, "slides/talk.pptx").expect("inside workspace");
        assert!(ok.starts_with(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
