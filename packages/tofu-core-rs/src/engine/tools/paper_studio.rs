//! Native interactive CCF-A Paper Studio tools wired directly into `ProductionToolPort`.
//!
//! Six modeless, workspace-confined, pure-Rust tools that turn even lightweight/fast
//! models (e.g. DeepSeek V4.1 Flash) into reliable CCF-A publication authors:
//! 1. `paper_frame` — scaffold publication-grade CCF-A LaTeX project + `refs.bib` + `sections/`
//! 2. `paper_figure` — render any of the 12 pure-vector TikZ/pgfplots archetypes (or CSV),
//!    standalone-compile with `pdflatex`, and auto-attach a 200-DPI PNG to vision
//! 3. `paper_table` — render zero-overhang `booktabs` + `adjustbox` ranked table with PNG preview
//! 4. `paper_algorithm` — render guaranteed-balanced `algorithm`/`algorithmic` pseudocode or
//!    left-accented pure-TikZ Key Insight/Takeaway callout box
//! 5. `paper_compile` — auto-sanitize sections (optional), compile locally with multi-pass
//!    `pdflatex`/`xelatex`/`lualatex` + `bibtex`, run full log/aux/font QA,
//!    and auto-attach a labeled multi-page PDF contact sheet to vision
//! 6. `paper_audit` — run the full CCF-A readiness gate suite (LaTeX syntax, tabular columns,
//!    smart numeric provenance vs. source files, citation audit, ablation arms,
//!    figure QA, anti-AI-slop & transition stuffing, empirical depth & orphan floats)

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use super::paper_figure_assets::expand_workspace_asset_placeholders;
use serde_json::{json, Value};
use tofu_paper::bib_citations;
use tofu_paper::build_runner::toolchain;
use tofu_paper::document_engine;
use tofu_paper::figure_audit_receipt::{
    self, sha256_file_hex, upsert_receipt_entry, FigureAuditReceiptEntry,
};
use tofu_paper::figure_visual_audit_receipt;
use tofu_paper::pdf_layout_physics;
use tofu_research::research::document as gates;
use tofu_research::research::exemplar_study;
use tofu_research::research::figure_blueprints;
use tofu_research::research::figure_depth_audit::{
    self, FigureAuditInput, FigureRole, PanelAlignment,
};
use tofu_research::research::figure_exemplars;
use tofu_research::research::figure_render::{self, FigureInput, FigureRenderRequest};
use tofu_research::research::figure_studio;
use tofu_research::research::figures::{self, PalettePreset};
use tofu_research::research::metric_reconcile;
use tofu_research::research::paper_depth::{
    self, AppendixSubstance, PaddingMetrics, PaperDepthInput,
};
use tofu_research::research::pre_writing_gate;
use tofu_research::research::proof_audit;
use tofu_research::research::venue;
use tofu_research::research::venue_migrate::{self, MigrationOptions};
use tofu_research::research::writing_craft;

use super::fs_ops::resolve_confined_path;
use super::media_inspect::load_sheet_as_verified_image;
use super::media_studio_tools::run_paid_media_generation_with_context;
use super::{MediaGenTool, SessionRole};
use crate::engine::types::MessageImage;

pub struct PaperStudioContext<'a> {
    pub workspace: &'a Path,
    pub owner_user_id: u64,
    pub session_role: SessionRole,
    pub fallback_approval_roots: &'a [PathBuf],
    pub media_provider: Option<&'a MediaGenTool>,
    pub panel_ctx: Option<&'a super::paper_panel::PaperPanelContext<'a>>,
}

/// Execute any native `paper_frame | paper_figure | paper_table | paper_algorithm | paper_compile | paper_audit`
/// tool in-process, returning `(json_output, optional_staged_vision_image)`.
pub fn run_paper_studio_tool(
    workspace: &Path,
    owner_user_id: u64,
    tool_name: &str,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let ctx = PaperStudioContext {
        workspace,
        owner_user_id,
        session_role: SessionRole::Unspecified,
        fallback_approval_roots: &[],
        media_provider: None,
        panel_ctx: None,
    };
    run_paper_studio_tool_with_context(&ctx, tool_name, args)
}

pub fn run_paper_studio_tool_with_context(
    ctx: &PaperStudioContext<'_>,
    tool_name: &str,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    match tool_name {
        "paper_frame" => run_paper_frame(ctx.workspace, args).map(|out| (out, None)),
        "paper_switch_venue" => run_paper_switch_venue(ctx.workspace, args).map(|out| (out, None)),
        "paper_figure" => run_paper_figure_with_context(ctx, args),
        "paper_table" => run_paper_table(ctx.workspace, args),
        "paper_algorithm" => run_paper_algorithm(ctx.workspace, args),
        "paper_compile" => run_paper_compile(ctx.workspace, ctx.owner_user_id, args),
        "paper_audit" => run_paper_audit(ctx, args).map(|out| (out, None)),
        "venue_submission_policy" => {
            super::submission_policy::run_tool(ctx.workspace, args).map(|out| (out, None))
        }
        other => Err(format!("unsupported Paper Studio tool '{other}'")),
    }
}

pub(super) fn now_millis_studio() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) fn run_mutool_graphic_audit(pdf_path: &Path, bbox_xml: &str) -> Value {
    let fail = |reason: String| document_engine::unverified_graphic_geometry_audit(&reason);
    let mut svg_cmd = Command::new("mutool");
    svg_cmd
        .args(["draw", "-q", "-F", "svg", "-o", "-"])
        .arg(pdf_path)
        .stdin(Stdio::null());
    let out = match run_paper_subprocess(
        &mut svg_cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::bbox_xml_max_bytes(),
        "paper_studio_mutool_svg",
    ) {
        Ok(out) => out,
        Err(err) => return fail(format!("mutool draw -F svg failed to execute: {err}")),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return fail(if detail.is_empty() {
            format!("mutool draw -F svg exited with status {}", out.status)
        } else {
            format!(
                "mutool draw -F svg exited with status {}: {detail}",
                out.status
            )
        });
    }
    if out.stdout_truncated {
        return fail("mutool draw -F svg output exceeded the byte limit".to_string());
    }
    let svg = String::from_utf8_lossy(&out.stdout);
    match document_engine::parse_mutool_svg_graphics(&svg) {
        Ok(svg_pages) => document_engine::audit_pdf_graphic_overlaps(bbox_xml, &svg_pages),
        Err(err) => fail(format!(
            "mutool draw -F svg output could not be parsed: {err}"
        )),
    }
}

fn stage_referenced_figure_assets(
    workspace: &Path,
    tex_out_dir: &Path,
    tmp_dir: &Path,
    tex_body: &str,
) {
    for rel_img in figures::extract_includegraphics_paths(tex_body) {
        let mut candidates = vec![tex_out_dir.join(&rel_img), workspace.join(&rel_img)];
        if let Some(parent) = tex_out_dir.parent() {
            candidates.push(parent.join(&rel_img));
        }
        // Also try common image extensions when omitted in `\includegraphics{foo}`.
        let ext_missing = Path::new(&rel_img).extension().is_none();
        if ext_missing {
            let base_cands = candidates.clone();
            for c in base_cands {
                for ext in ["pdf", "png", "jpg", "jpeg"] {
                    candidates.push(c.with_extension(ext));
                }
            }
        }
        if let Some(src) = candidates.into_iter().find(|p| p.is_file()) {
            let dst = tmp_dir.join(&rel_img);
            if let Some(dp) = dst.parent() {
                let _ = std::fs::create_dir_all(dp);
            }
            if src.extension() != dst.extension() {
                if let Some(ext) = src.extension() {
                    let _ = std::fs::copy(&src, dst.with_extension(ext));
                }
            }
            let _ = std::fs::copy(&src, &dst);
        }
    }
}

fn is_pure_numeric_tick_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let has_word = trimmed.split_whitespace().any(|tok| {
        let mut run = 0usize;
        for c in tok.chars() {
            if c.is_ascii_alphabetic() {
                run += 1;
                if run >= 2 {
                    return true;
                }
            } else {
                run = 0;
            }
        }
        false
    });
    !has_word
}

fn extract_bbox_text_metrics(bbox_xml: &str) -> (Vec<String>, usize, Option<f64>) {
    static RE_BLOCK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_LINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_WORD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re_block = RE_BLOCK.get_or_init(|| {
        regex::Regex::new(r#"(?s)<block\b[^>]*>(.*?)</block>"#).expect("static block regex")
    });
    let re_line = RE_LINE.get_or_init(|| {
        regex::Regex::new(r#"(?s)<line\b[^>]*>(.*?)</line>"#).expect("static line regex")
    });
    let re_word = RE_WORD.get_or_init(|| {
        regex::Regex::new(
            r#"<word\s+xMin="([0-9.]+)"\s+yMin="([0-9.]+)"\s+xMax="([0-9.]+)"\s+yMax="([0-9.]+)">([^<]*)</word>"#,
        )
        .expect("static word regex")
    });

    let mut heights: Vec<f64> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut seen_labels: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut max_block_prose_chars: usize = 0;

    let mut process_block = |block_xml: &str| {
        let mut line_slices: Vec<&str> = re_line
            .captures_iter(block_xml)
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect();
        if line_slices.is_empty() {
            line_slices.push(block_xml);
        }
        let mut block_non_tick_lines: Vec<String> = Vec::new();
        for line_xml in line_slices {
            let mut line_words: Vec<(String, f64)> = Vec::new();
            let mut line_max_h: f64 = 0.0;
            for cap in re_word.captures_iter(line_xml) {
                let y0: f64 = cap[2].parse().unwrap_or(0.0);
                let y1: f64 = cap[4].parse().unwrap_or(0.0);
                let txt = cap[5]
                    .replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .trim()
                    .to_string();
                if txt.is_empty() {
                    continue;
                }
                let h = (y1 - y0).abs();
                if (2.0..=60.0).contains(&h) {
                    line_max_h = line_max_h.max(h);
                }
                line_words.push((txt, h));
            }
            for (txt, h) in &line_words {
                if !(2.0..=60.0).contains(h) {
                    continue;
                }
                // Skip standalone non-alphanumeric combining marks (e.g. LaTeX math `ˆ` accents)
                // and genuine math sub/superscripts (< 78% of an already legible line's base height)
                // so standard Computer Modern math subscripts like `\hat{\beta}_{\mathrm{emp}}`
                // do not falsely trip the 7pt house font floor while uniformly tiny labels still do.
                let is_lone_symbol = txt.chars().count() == 1
                    && !txt.chars().next().is_some_and(char::is_alphanumeric);
                let is_math_script =
                    line_max_h >= 7.5 && *h < line_max_h * 0.78 && txt.chars().count() <= 4;
                if !is_lone_symbol && !is_math_script {
                    heights.push(*h);
                }
            }
            let line_text = line_words
                .into_iter()
                .map(|(w, _)| w)
                .collect::<Vec<_>>()
                .join(" ");
            if line_text.is_empty() || is_pure_numeric_tick_line(&line_text) {
                continue;
            }
            if labels.len() < 32 && seen_labels.insert(line_text.clone()) {
                labels.push(line_text.clone());
            }
            block_non_tick_lines.push(line_text);
        }
        if !block_non_tick_lines.is_empty() {
            // `pdftotext -bbox-layout` groups vertical columns of axis tick labels or legend
            // entries into a single `<block>`. Distinguish a stacked list of short discrete
            // axis/legend labels from an actual multi-line wrapped prose paragraph.
            let is_discrete_label_column = block_non_tick_lines.len() >= 3
                && block_non_tick_lines.iter().all(|l| {
                    let chars = l.chars().count();
                    let words = l.split_whitespace().count();
                    let starts_lower = l.chars().next().is_some_and(|c| c.is_ascii_lowercase());
                    let has_sentence_punct = l.contains(". ")
                        || l.contains("; ")
                        || l.ends_with('.')
                        || l.ends_with('!');
                    chars <= 28 && words <= 4 && !starts_lower && !has_sentence_punct
                });
            let block_prose = if is_discrete_label_column {
                block_non_tick_lines
                    .iter()
                    .map(|l| l.chars().count())
                    .max()
                    .unwrap_or(0)
            } else {
                block_non_tick_lines.join(" ").chars().count()
            };
            max_block_prose_chars = max_block_prose_chars.max(block_prose);
        }
    };

    let mut found_blocks = false;
    for cap in re_block.captures_iter(bbox_xml) {
        if let Some(inner) = cap.get(1) {
            found_blocks = true;
            process_block(inner.as_str());
        }
    }
    if !found_blocks {
        process_block(bbox_xml);
    }

    let p10_pt = if heights.is_empty() {
        None
    } else {
        heights.sort_by(|a, b| a.total_cmp(b));
        let idx = (heights.len() / 10).min(heights.len().saturating_sub(1));
        Some((heights[idx] * 100.0).round() / 100.0)
    };
    (labels, max_block_prose_chars, p10_pt)
}

pub(super) fn figure_receipt_root_for(workspace: &Path, asset_path: &Path) -> PathBuf {
    // Place `.tofu/figure_audits.json` at the nearest manuscript directory carrying `main.tex`
    // or `.tofu_paper_meta.json`, falling back to workspace root.
    let mut cur = asset_path.parent();
    while let Some(dir) = cur {
        if dir.join("main.tex").is_file()
            || dir.join("main_icml.tex").is_file()
            || dir.join(".tofu_paper_meta.json").is_file()
        {
            return dir.to_path_buf();
        }
        if dir == workspace {
            break;
        }
        cur = dir.parent();
    }
    workspace.to_path_buf()
}

/// Parse `pdfimages -list` output to measure embedded raster image count,
/// maximum pixel area, and rendered raster area fraction over the PDF page.
fn parse_pdfimages_list_coverage(
    stdout: &str,
    page_w_pt: Option<f64>,
    page_h_pt: Option<f64>,
) -> (usize, u64, f64) {
    let mut raster_count = 0usize;
    let mut max_pixels = 0u64;
    let mut total_area_pt2 = 0.0f64;
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // Format: page num type width height color comp bpc enc interp obj ID x-ppi y-ppi size ratio
        if cols.len() < 14 {
            continue;
        }
        if cols[0].parse::<u32>().is_err() || cols[2] != "image" {
            continue;
        }
        let Ok(w_px) = cols[3].parse::<u64>() else {
            continue;
        };
        let Ok(h_px) = cols[4].parse::<u64>() else {
            continue;
        };
        raster_count += 1;
        max_pixels = max_pixels.max(w_px.saturating_mul(h_px));
        let x_ppi = cols[12]
            .parse::<f64>()
            .ok()
            .filter(|v| *v > 1.0)
            .unwrap_or(150.0);
        let y_ppi = cols[13]
            .parse::<f64>()
            .ok()
            .filter(|v| *v > 1.0)
            .unwrap_or(150.0);
        total_area_pt2 += ((w_px as f64) / x_ppi * 72.0) * ((h_px as f64) / y_ppi * 72.0);
    }
    let page_area = match (page_w_pt, page_h_pt) {
        (Some(w), Some(h)) if w > 1.0 && h > 1.0 => w * h,
        _ => 0.0,
    };
    let frac = if page_area > 0.0 {
        (total_area_pt2 / page_area).clamp(0.0, 1.0)
    } else if max_pixels >= 40_000 {
        0.25
    } else {
        0.0
    };
    (raster_count, max_pixels, (frac * 1000.0).round() / 1000.0)
}

pub(super) fn inspect_pdf_raster_coverage(
    pdf_path: &Path,
    page_w_pt: Option<f64>,
    page_h_pt: Option<f64>,
) -> (usize, u64, f64) {
    let mut cmd = Command::new("pdfimages");
    cmd.args(["-list"]).arg(pdf_path);
    match run_paper_subprocess(&mut cmd, Duration::from_secs(10), 256 * 1024, "pdfimages") {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            parse_pdfimages_list_coverage(&text, page_w_pt, page_h_pt)
        }
        _ => (0, 0, 0.0),
    }
}

pub(super) fn record_figure_audit_receipt(
    workspace: &Path,
    asset_path: &Path,
    figure_label: Option<String>,
    role: FigureRole,
    target_width_cm: f64,
    palette: PalettePreset,
    bbox_xml: Option<&str>,
    visual_geometry_audit: &Value,
    graphic_audit: Option<&Value>,
    pixel_audit: &Value,
    panel_width_fraction: f64,
    panel_gutter_cm: f64,
    panel_vertical_alignment: PanelAlignment,
    t2i_assisted: bool,
    box_count: Option<usize>,
    concrete_examples: Option<usize>,
    has_quantitative_values: Option<bool>,
) -> Option<FigureAuditReceiptEntry> {
    if visual_geometry_audit["unverified"].as_bool() == Some(true)
        || graphic_audit.is_some_and(|g| g["unverified"].as_bool() == Some(true))
    {
        return None;
    }
    let sha = sha256_file_hex(asset_path)?;
    let receipt_root = figure_receipt_root_for(workspace, asset_path);
    let rel_from_receipt = asset_path
        .strip_prefix(&receipt_root)
        .unwrap_or(asset_path)
        .to_string_lossy()
        .replace('\\', "/");
    let (labels, prose_chars, raw_p10_pt) = bbox_xml
        .map(extract_bbox_text_metrics)
        .unwrap_or_else(|| (Vec::new(), 0, None));
    let shrink = visual_geometry_audit["shrink_factor"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    let min_font_pt = visual_geometry_audit["min_effective_font_pt"]
        .as_f64()
        .or_else(|| raw_p10_pt.map(|pt| (pt * shrink * 100.0).round() / 100.0))
        .unwrap_or(8.0);
    let text_overlaps = visual_geometry_audit["total_text_overlaps"]
        .as_u64()
        .unwrap_or(0) as usize;
    let graphic_overlaps = graphic_audit
        .and_then(|g| g["total_graphic_overlaps"].as_u64())
        .unwrap_or(0) as usize;
    let edge_clipped = pixel_audit["edge_clipped"].as_bool().unwrap_or(false);
    let native_w_pt = visual_geometry_audit["page_width_pt"].as_f64();
    let native_h_pt = visual_geometry_audit["page_height_pt"].as_f64();
    let caption_dependent = labels.is_empty();
    let entry = FigureAuditReceiptEntry {
        asset_rel_path: rel_from_receipt,
        asset_sha256: sha,
        figure_label,
        role,
        printed_width_mm: Some((target_width_cm * 10.0 * 10.0).round() / 10.0),
        native_width_pt: native_w_pt,
        native_height_pt: native_h_pt,
        box_count,
        concrete_examples,
        has_quantitative_values,
        labels,
        label_budget_chars: None,
        is_decorative_only: false,
        prose_chars,
        caption_dependent,
        panel_width_fraction,
        panel_gutter_cm,
        panel_vertical_alignment,
        font_size_pt: min_font_pt,
        palette,
        text_overlaps,
        graphic_overlaps,
        edge_clipped,
        t2i_assisted,
        measured_at_ms: now_millis_studio(),
    };
    let _ = upsert_receipt_entry(&receipt_root, entry.clone());
    if receipt_root != workspace {
        let mut ws_entry = entry.clone();
        ws_entry.asset_rel_path = rel_display(workspace, asset_path);
        let _ = upsert_receipt_entry(workspace, ws_entry);
    }
    Some(entry)
}

pub(super) fn rel_display(workspace: &Path, path: &Path) -> String {
    path.strip_prefix(workspace)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Run a non-interactive subprocess with `stdin` closed (`Stdio::null()`),
/// delegating to `tofu-paper`'s shared bounded runner with the engine's
/// `REAP_GRACE_MS` teardown grace window.
pub(in crate::engine) fn run_bounded_subprocess(
    command: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    context: &str,
) -> std::io::Result<toolchain::BoundedOutput> {
    command.stdin(Stdio::null());
    toolchain::run_command_bounded_with_grace(
        command,
        timeout,
        max_stream_bytes,
        Duration::from_millis(super::command::REAP_GRACE_MS),
        context,
    )
}

/// Run a paper-pipeline helper/compiler subprocess through `tofu-paper`'s
/// shared bounded runner while honoring the engine's `REAP_GRACE_MS`.
pub(in crate::engine) fn run_paper_subprocess(
    command: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    context: &str,
) -> std::io::Result<toolchain::BoundedOutput> {
    run_bounded_subprocess(command, timeout, max_stream_bytes, context)
}

fn run_pdflatex_cmd(
    work_dir: &Path,
    tex_name: &str,
    engine: &str,
    passes: usize,
) -> (bool, String) {
    let mut last_log = String::new();
    for _ in 0..passes {
        let mut cmd = toolchain::build_sandboxed_tex_command(engine, work_dir, tex_name);
        let out = match run_paper_subprocess(
            &mut cmd,
            toolchain::tex_compile_timeout(),
            toolchain::subprocess_output_max_bytes(),
            "paper_studio_tex",
        ) {
            Ok(o) => o,
            Err(e) => return (false, format!("failed to launch {engine}: {e}")),
        };
        let stem = tex_name.strip_suffix(".tex").unwrap_or(tex_name);
        let log_path = work_dir.join(format!("{stem}.log"));
        last_log = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|_| String::from_utf8_lossy(&out.stdout).into_owned());
        if !out.status.success() {
            return (false, last_log);
        }
    }
    (true, last_log)
}

fn finish_reference_layout(mut typeset: impl FnMut(usize) -> (bool, String)) -> (bool, String) {
    // BibTeX citations can shift a column break on the cross-reference pass.
    // lineno renders with the previous pass's column map while writing a new one.
    let stale = |log: &str| log.contains("Package lineno Warning: Line number reference failed");
    let result = typeset(2);
    if !result.0 || !stale(&result.1) {
        return result;
    }
    let (ok, log) = typeset(1);
    if ok && stale(&log) {
        return (false, format!("! Review line numbers did not stabilize. Check column breaks before publishing.\n{log}"));
    }
    (ok, log)
}

pub(super) fn render_single_pdf_png(pdf_path: &Path, png_stem: &Path, dpi: u32) -> Option<PathBuf> {
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-r", &dpi.to_string(), "-singlefile", "--"])
        .arg(pdf_path)
        .arg(png_stem)
        .stdin(Stdio::null());
    let ok = run_paper_subprocess(
        &mut cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::subprocess_output_max_bytes(),
        "paper_studio_pdftoppm",
    )
    .is_ok_and(|o| o.status.success());
    if !ok {
        return None;
    }
    let png = png_stem.with_extension("png");
    png.is_file().then_some(png)
}

pub(in crate::engine) fn check_embedded_fonts(pdf_path: &Path) -> Option<bool> {
    let mut cmd = Command::new("pdffonts");
    cmd.arg("--").arg(pdf_path).stdin(Stdio::null());
    let output = run_paper_subprocess(
        &mut cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::subprocess_output_max_bytes(),
        "paper_studio_pdffonts",
    )
    .ok()?;
    if !output.status.success() || output.stdout_truncated {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut saw_font = false;
    for line in stdout.lines().skip(2) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 {
            saw_font = true;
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

pub(super) fn run_pdftotext_bbox(pdf_path: &Path) -> Option<String> {
    let mut cmd = Command::new("pdftotext");
    cmd.args(["-bbox-layout", "--"])
        .arg(pdf_path)
        .arg("-")
        .stdin(Stdio::null());
    let output = run_paper_subprocess(
        &mut cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::bbox_xml_max_bytes(),
        "paper_studio_pdftotext",
    )
    .ok()?;
    if !output.status.success() || output.stdout_truncated {
        return None;
    }
    let xml = String::from_utf8_lossy(&output.stdout).into_owned();
    (!xml.trim().is_empty()).then_some(xml)
}

/// Pure-Rust pixel-level aesthetic audit of a cropped standalone figure/table PNG:
/// measures physical cm dimensions, ink coverage, and 1-pixel outer-border clipping.
pub(super) fn audit_figure_preview_png(png_path: &Path, dpi: u32) -> Option<Value> {
    use tofu_media_studio::motion::cinema::image_ops::load_rgb_f32;
    let img = load_rgb_f32(png_path).ok()?;
    let w = img.width;
    let h = img.height;
    if w == 0 || h == 0 {
        return None;
    }
    let mut ink_pixels = 0usize;
    let mut top_clip = 0usize;
    let mut bot_clip = 0usize;
    let mut left_clip = 0usize;
    let mut right_clip = 0usize;
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = img.get(x, y);
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            if lum < 0.96 {
                ink_pixels += 1;
                if y == 0 {
                    top_clip += 1;
                }
                if y + 1 == h {
                    bot_clip += 1;
                }
                if x == 0 {
                    left_clip += 1;
                }
                if x + 1 == w {
                    right_clip += 1;
                }
            }
        }
    }
    let total = (w * h) as f64;
    let ink_ratio = (ink_pixels as f64) / total;
    let dpi_f = (dpi.max(72)) as f64;
    let width_cm = (w as f64 / dpi_f) * 2.54;
    let height_cm = (h as f64 / dpi_f) * 2.54;
    let mut clipped_edges = Vec::new();
    if top_clip > 0 {
        clipped_edges.push("top");
    }
    if bot_clip > 0 {
        clipped_edges.push("bottom");
    }
    if left_clip > 0 {
        clipped_edges.push("left");
    }
    if right_clip > 0 {
        clipped_edges.push("right");
    }
    Some(json!({
        "width_px": w,
        "height_px": h,
        "width_cm": (width_cm * 100.0).round() / 100.0,
        "height_cm": (height_cm * 100.0).round() / 100.0,
        "aspect_ratio": ((w as f64 / h as f64) * 100.0).round() / 100.0,
        "ink_ratio": (ink_ratio * 10000.0).round() / 10000.0,
        "edge_clipped": !clipped_edges.is_empty(),
        "clipped_edges": clipped_edges,
    }))
}

/// Pure-Rust pixel-level whitespace & column-balance audit for a rendered manuscript page PNG.
fn audit_page_preview_png(
    png_path: &Path,
    page_num: usize,
    total_pages: usize,
    two_column: bool,
) -> Option<Value> {
    use tofu_media_studio::motion::cinema::image_ops::load_rgb_f32;
    let img = load_rgb_f32(png_path).ok()?;
    let w = img.width;
    let h = img.height;
    if w < 10 || h < 10 {
        return None;
    }
    // Exclude outer 5% running header/footer bands when measuring body ink & column balance.
    let y0 = (h as f64 * 0.06) as usize;
    let y1 = (h as f64 * 0.94) as usize;
    let mid_x = w / 2;
    let mut total_ink = 0usize;
    let mut left_ink = 0usize;
    let mut right_ink = 0usize;
    let mut body_px = 0usize;
    for y in y0..y1 {
        for x in 0..w {
            body_px += 1;
            let [r, g, b] = img.get(x, y);
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            if lum < 0.96 {
                total_ink += 1;
                if x < mid_x {
                    left_ink += 1;
                } else {
                    right_ink += 1;
                }
            }
        }
    }
    let body_f = (body_px.max(1)) as f64;
    let ink_ratio = total_ink as f64 / body_f;
    let left_ratio = left_ink as f64 / (body_f * 0.5);
    let right_ratio = right_ink as f64 / (body_f * 0.5);
    let sparse_non_final = page_num < total_pages && ink_ratio < 0.035;
    Some(json!({
        "page": page_num,
        "ink_ratio": (ink_ratio * 10000.0).round() / 10000.0,
        "two_column": two_column,
        "left_col_ink_ratio": (left_ratio * 10000.0).round() / 10000.0,
        "right_col_ink_ratio": (right_ratio * 10000.0).round() / 10000.0,
        "sparse_non_final": sparse_non_final,
    }))
}

fn load_paper_meta(project_dir: &Path) -> Value {
    std::fs::read_to_string(project_dir.join(".tofu_paper_meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn manuscript_visual_mode(
    meta: &Value,
    venue_label: &str,
    stage: &str,
    main: &str,
) -> (bool, document_engine::PdfVisualMode) {
    let imported_review = venue_label.trim().is_empty() && venue::uses_acl_review_layout(main);
    let two_column = meta["two_column"]
        .as_bool()
        .unwrap_or_else(|| imported_review || venue::venue_is_two_column(venue_label));
    let acl = imported_review || venue::venue_is_acl_family(venue_label);
    let is_acl_review =
        acl && !stage.eq_ignore_ascii_case("camera_ready") && !stage.eq_ignore_ascii_case("final");
    let margin_pt = if acl { 65.0 } else { 50.0 };
    (
        two_column,
        document_engine::PdfVisualMode::ManuscriptPage {
            two_column,
            margin_left_pt: margin_pt,
            margin_right_pt: margin_pt,
            is_acl_review,
        },
    )
}

pub(super) fn render_pdf_pages(pdf_path: &Path, out_dir: &Path, dpi: u32) -> Vec<PathBuf> {
    let _ = std::fs::create_dir_all(out_dir);
    // Clean stale page PNGs from prior shorter/longer builds so the contact sheet is exact.
    if let Ok(entries) = std::fs::read_dir(out_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("page-") && n.ends_with(".png"))
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let prefix = out_dir.join("page");
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-r", &dpi.to_string(), "--"])
        .arg(pdf_path)
        .arg(&prefix)
        .stdin(Stdio::null());
    let ok = run_paper_subprocess(
        &mut cmd,
        toolchain::helper_subprocess_timeout(),
        toolchain::subprocess_output_max_bytes(),
        "paper_studio_pdftoppm_pages",
    )
    .is_ok_and(|o| o.status.success());
    if !ok {
        return Vec::new();
    }
    let mut pngs: Vec<PathBuf> = std::fs::read_dir(out_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("page-") && n.ends_with(".png"))
        })
        .collect();
    // Sort numerically by page number (`page-1.png`, `page-2.png`, ..., `page-10.png`).
    pngs.sort_by_key(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("page-"))
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(usize::MAX)
    });
    pngs
}

pub(super) fn compose_pages_contact_sheet_numbered(
    page_pngs: &[(usize, PathBuf)],
    out_path: &Path,
) -> Option<PathBuf> {
    use tofu_media_studio::motion::cinema::image_ops::{
        compose_grid, draw_label, encode_jpeg_bytes, load_rgb_f32, resize_rgb,
    };
    if page_pngs.is_empty() {
        return None;
    }
    let tile_w = 520usize;
    let tile_h = 674usize;
    let mut tiles = Vec::new();
    for (page_num, p) in page_pngs.iter().take(12) {
        if let Ok(img) = load_rgb_f32(p) {
            let mut tile = resize_rgb(&img, tile_w, tile_h);
            draw_label(
                &mut tile,
                12,
                12,
                &format!("PAGE {page_num}"),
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
        2..=4 => 2,
        _ => 3,
    };
    let grid = compose_grid(&tiles, cols);
    let bytes = encode_jpeg_bytes(&grid, 86).ok()?;
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(out_path, bytes).ok()?;
    Some(out_path.to_path_buf())
}

fn compose_pages_contact_sheet(page_pngs: &[PathBuf], out_path: &Path) -> Option<PathBuf> {
    let numbered: Vec<(usize, PathBuf)> = page_pngs
        .iter()
        .enumerate()
        .map(|(i, p)| (i + 1, p.clone()))
        .collect();
    compose_pages_contact_sheet_numbered(&numbered, out_path)
}

/// Recursively inline `\input{...}` / `\include{...}` directives from `main_tex`
/// into a single expanded LaTeX string for holistic publication-craft and figure coverage audits.
pub(super) fn assemble_expanded_tex(project_dir: &Path, main_tex: &Path) -> String {
    fn expand_rec(
        project_dir: &Path,
        path: &Path,
        depth: usize,
        seen: &mut HashSet<PathBuf>,
    ) -> String {
        if depth > 6 {
            return String::new();
        }
        let canon = path.to_path_buf();
        if !seen.insert(canon.clone()) {
            return String::new();
        }
        let Ok(raw) = std::fs::read_to_string(path) else {
            seen.remove(&canon);
            return String::new();
        };
        static RE_INP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re_inp = RE_INP.get_or_init(|| {
            regex::Regex::new(r"\\(?:input|include)\s*\{([^}]+)\}").expect("input regex")
        });
        let mut out = String::with_capacity(raw.len());
        for line in raw.lines() {
            // Preserve commented lines as-is without expanding commented-out `\input`.
            let mut active_end = line.len();
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'%' {
                    active_end = i;
                    break;
                }
                i += 1;
            }
            let active = &line[..active_end];
            if re_inp.is_match(active) {
                let replaced = re_inp.replace_all(active, |caps: &regex::Captures<'_>| {
                    let target = caps[1].trim();
                    if target.is_empty() || target.contains("..") || target.starts_with('/') {
                        return caps[0].to_string();
                    }
                    let cand = if target.ends_with(".tex") {
                        project_dir.join(target)
                    } else {
                        project_dir.join(format!("{target}.tex"))
                    };
                    if cand.is_file() {
                        expand_rec(project_dir, &cand, depth + 1, seen)
                    } else {
                        caps[0].to_string()
                    }
                });
                out.push_str(&replaced);
            } else {
                out.push_str(active);
            }
            out.push('\n');
        }
        seen.remove(&canon);
        out
    }
    let mut seen = HashSet::new();
    expand_rec(project_dir, main_tex, 0, &mut seen)
}

/// Extract distinct main-body (pre-`\appendix`) graphic asset paths referenced via
/// `\includegraphics{...}`, normalized relative to `project_dir` when present on disk.
pub(super) fn extract_main_body_graphic_paths(project_dir: &Path, main_tex: &Path) -> Vec<String> {
    let expanded = assemble_expanded_tex(project_dir, main_tex);
    let body = if let Some(idx) = expanded.find("\\appendix") {
        &expanded[..idx]
    } else {
        expanded.as_str()
    };
    static RE_INC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re_inc = RE_INC.get_or_init(|| {
        regex::Regex::new(r"\\includegraphics(?:\[[^\]]*\])?\s*\{([^}]+)\}").expect("inc regex")
    });
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cap in re_inc.captures_iter(body) {
        let raw = cap[1].trim();
        if raw.is_empty() || raw.contains("..") || raw.starts_with('/') {
            continue;
        }
        let candidates = [
            project_dir.join(raw),
            project_dir.join(format!("{raw}.pdf")),
            project_dir.join(format!("{raw}.png")),
            project_dir.join(format!("{raw}.jpg")),
            project_dir.join(format!("{raw}.jpeg")),
        ];
        if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
            let rel = found
                .strip_prefix(project_dir)
                .unwrap_or(&found)
                .to_string_lossy()
                .replace('\\', "/");
            if seen.insert(rel.clone()) {
                out.push(rel);
            }
        }
    }
    out
}

/// Extract `\begin{table}...\end{table}` and `\begin{table*}...\end{table*}` blocks inlined
/// directly inside section `.tex` files so `booktabs_table_quality_audit_in_project` audits ALL
/// manuscript tables, not only standalone `tables/*.tex` files.
fn extract_inline_tables_from_tex(sid: &str, tex: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut idx = 0usize;
    while cursor < tex.len() {
        let rest = &tex[cursor..];
        let next_star = rest.find("\\begin{table*}");
        let next_plain = rest.find("\\begin{table}");
        let (rel_start, end_tag) = match (next_star, next_plain) {
            (Some(a), Some(b)) if a <= b => (a, "\\end{table*}"),
            (Some(_), Some(b)) => (b, "\\end{table}"),
            (Some(a), None) => (a, "\\end{table*}"),
            (None, Some(b)) => (b, "\\end{table}"),
            (None, None) => break,
        };
        let abs_start = cursor + rel_start;
        if let Some(rel_end) = tex[abs_start..].find(end_tag) {
            let abs_end = abs_start + rel_end + end_tag.len();
            idx += 1;
            out.push((
                format!("{sid}#inline_table_{idx}"),
                tex[abs_start..abs_end].to_string(),
            ));
            cursor = abs_end;
        } else {
            break;
        }
    }
    out
}

// ── Official Venue Kit Verification & Fetching ──────────────────────────

fn edition_files_verified_in_dir(dir: &Path, edition: &Value) -> bool {
    let Some(files) = edition.get("files").and_then(Value::as_object) else {
        return false;
    };
    if files.is_empty() {
        return false;
    }
    for (rel, pin_val) in files {
        let Some(expected_sha) = pin_val.as_str() else {
            return false;
        };
        let path = dir.join(rel);
        let Some(actual_sha) = sha256_file_hex(&path) else {
            return false;
        };
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            return false;
        }
    }
    true
}

fn copy_edition_files_from_dir(
    src_dir: &Path,
    dest_dir: &Path,
    edition: &Value,
) -> Result<Vec<String>, String> {
    let Some(files) = edition.get("files").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut copied = Vec::new();
    for rel in files.keys() {
        let src = src_dir.join(rel);
        if !src.is_file() {
            return Err(format!("missing kit file {rel} in {}", src_dir.display()));
        }
        let dst = dest_dir.join(rel);
        if src != dst {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create kit parent dir: {e}"))?;
            }
            std::fs::copy(&src, &dst)
                .map_err(|e| format!("failed to install kit file {rel}: {e}"))?;
        }
        copied.push(rel.clone());
    }
    copied.sort();
    Ok(copied)
}

fn fetch_and_verify_official_kit_archive(edition: &Value) -> Result<Value, String> {
    use std::io::Read as _;
    let url = edition
        .pointer("/archive/url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "edition has no pinned archive.url".to_string())?;
    let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
        .timeout(Duration::from_secs(45))
        .user_agent("ToFu-Paper-Client/1.0");
    let response = client
        .get(url)
        .call()
        .map_err(|e| format!("official archive fetch failed ({url}): {e}"))?;
    let final_url = response.final_url().to_string();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(tofu_research::zip_util::MAX_RESEARCH_ARCHIVE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("official archive read failed ({url}): {e}"))?;
    venue::verify_pinned_archive(edition, &bytes, &final_url).map_err(|e| e.to_string())
}

struct ResolvedKitInstall {
    kit_value: Option<Value>,
    kit_source: String,
    installed_files: Vec<String>,
    hash_verified: bool,
    note: Option<String>,
}

/// Resolve, verify, and install official venue style files into `project_dir`:
/// 1. Explicit `kit_dir` (must match pinned SHA-256 hashes when an edition is pinned)
/// 2. Already-verified pinned files in `project_dir` or `<project_dir>/.tofu/venue_kits/<edition_id>/`
/// 3. Online fetch + SHA-256 verification of `edition.archive.url` when `fetch_official_kit == true`
/// 4. Local matching `main_style_file` in `project_dir` (marked `hash_verified = false` if hash differs)
/// 5. Offline fallback (`kit_value = None`) when `allow_fallback_on_offline == true`
fn resolve_and_install_venue_kit(
    workspace: &Path,
    project_dir: &Path,
    edition: Option<&Value>,
    kit_dir_arg: Option<&str>,
    fetch_official_kit: bool,
    allow_fallback_on_offline: bool,
) -> Result<ResolvedKitInstall, String> {
    let Some(ed) = edition else {
        return Ok(ResolvedKitInstall {
            kit_value: None,
            kit_source: "fallback_no_catalog_edition".to_string(),
            installed_files: Vec::new(),
            hash_verified: false,
            note: None,
        });
    };
    let eid = ed
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    // 1. Explicit local kit_dir
    if let Some(raw_kd) = kit_dir_arg.map(str::trim).filter(|s| !s.is_empty()) {
        let kd = resolve_confined_path(workspace, raw_kd)?;
        if !kd.is_dir() {
            return Err(format!("kit_dir does not exist: {}", kd.display()));
        }
        let hash_ok = edition_files_verified_in_dir(&kd, ed);
        if !hash_ok {
            // Check whether at least `main_style_file` is present when user supplied a custom kit dir
            let main_sty = ed
                .get("main_style_file")
                .and_then(Value::as_str)
                .unwrap_or("");
            if main_sty.is_empty() || !kd.join(main_sty).is_file() {
                return Err(format!(
                    "kit_dir '{}' does not contain verified style files for {eid} (missing `{main_sty}`)",
                    kd.display()
                ));
            }
            let mut copied = Vec::new();
            if let Some(files) = ed.get("files").and_then(Value::as_object) {
                for rel in files.keys() {
                    let src = kd.join(rel);
                    if src.is_file() {
                        let dst = project_dir.join(rel);
                        if src != dst {
                            let _ = std::fs::copy(&src, &dst);
                        }
                        copied.push(rel.clone());
                    }
                }
            }
            return Ok(ResolvedKitInstall {
                kit_value: Some(ed.clone()),
                kit_source: format!("local_kit_dir_unverified:{}", rel_display(workspace, &kd)),
                installed_files: copied,
                hash_verified: false,
                note: Some(format!(
                    "Installed local style files from {} for {eid}, but SHA-256 differed from the pinned official archive (submission_ready=false until pinned hashes match)",
                    rel_display(workspace, &kd)
                )),
            });
        }
        let copied = copy_edition_files_from_dir(&kd, project_dir, ed)?;
        return Ok(ResolvedKitInstall {
            kit_value: Some(ed.clone()),
            kit_source: format!("local_kit_dir_verified:{}", rel_display(workspace, &kd)),
            installed_files: copied,
            hash_verified: true,
            note: None,
        });
    }

    // 2. Verified pinned kit already in `project_dir`
    if edition_files_verified_in_dir(project_dir, ed) {
        let files = ed
            .get("files")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        return Ok(ResolvedKitInstall {
            kit_value: Some(ed.clone()),
            kit_source: "project_dir_verified".to_string(),
            installed_files: files,
            hash_verified: true,
            note: None,
        });
    }

    // 3. Verified pinned kit cached under `<project_dir>/.tofu/venue_kits/<edition_id>/`
    let cache_dir = project_dir.join(".tofu").join("venue_kits").join(&eid);
    if cache_dir.is_dir() && edition_files_verified_in_dir(&cache_dir, ed) {
        let copied = copy_edition_files_from_dir(&cache_dir, project_dir, ed)?;
        return Ok(ResolvedKitInstall {
            kit_value: Some(ed.clone()),
            kit_source: format!("cached_verified_kit:{eid}"),
            installed_files: copied,
            hash_verified: true,
            note: None,
        });
    }

    // 4. Online fetch & cryptographic verification of official pinned archive
    let mut fetch_err_note: Option<String> = None;
    if fetch_official_kit && ed.pointer("/archive/url").and_then(Value::as_str).is_some() {
        match fetch_and_verify_official_kit_archive(ed) {
            Ok(verified) => {
                let _ = venue::extract_verified_kit_files(&verified, &cache_dir);
                let extracted = venue::extract_verified_kit_files(&verified, project_dir)
                    .map_err(|e| format!("failed to extract verified kit for {eid}: {e}"))?;
                return Ok(ResolvedKitInstall {
                    kit_value: Some(ed.clone()),
                    kit_source: format!("fetched_pinned_official_archive:{eid}"),
                    installed_files: extracted,
                    hash_verified: true,
                    note: verified["note"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                });
            }
            Err(err) => {
                if !allow_fallback_on_offline {
                    return Err(format!(
                        "official kit fetch/verification failed for {eid} (and allow_fallback_on_offline=false): {err}"
                    ));
                }
                fetch_err_note = Some(format!(
                    "Could not fetch official pinned kit for {eid} ({err}); framed with authentic local fallback (submission_ready=false until official kit is installed)."
                ));
            }
        }
    }

    // 5. Local matching `main_style_file` already present in `project_dir` (e.g. user-imported Overleaf kit)
    if let Some(main_sty) = ed.get("main_style_file").and_then(Value::as_str) {
        if project_dir.join(main_sty).is_file() {
            let mut present = vec![main_sty.to_string()];
            if let Some(files) = ed.get("files").and_then(Value::as_object) {
                for rel in files.keys() {
                    if rel != main_sty && project_dir.join(rel).is_file() {
                        present.push(rel.clone());
                    }
                }
            }
            return Ok(ResolvedKitInstall {
                kit_value: Some(ed.clone()),
                kit_source: "project_dir_local_sty".to_string(),
                installed_files: present,
                hash_verified: false,
                note: fetch_err_note.or_else(|| {
                    Some(format!(
                        "Using local `{main_sty}` present in project_dir (not all pinned hashes matched `{eid}`)."
                    ))
                }),
            });
        }
    }

    Ok(ResolvedKitInstall {
        kit_value: None,
        kit_source: "fallback_ccfa_frame".to_string(),
        installed_files: Vec::new(),
        hash_verified: false,
        note: fetch_err_note,
    })
}

// ── 1. `paper_frame` ─────────────────────────────────────────────────────

fn run_paper_frame(workspace: &Path, args: &Value) -> Result<String, String> {
    let raw_dir = args
        .get("project_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let project_dir = resolve_confined_path(workspace, raw_dir)?;
    let sections_dir = project_dir.join("sections");
    let figures_dir = project_dir.join("figures");
    let tables_dir = project_dir.join("tables");
    for d in [&project_dir, &sections_dir, &figures_dir, &tables_dir] {
        std::fs::create_dir_all(d).map_err(|e| format!("failed to create {}: {e}", d.display()))?;
    }

    let venue_label = args
        .get("venue")
        .or_else(|| args.get("venue_label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("ICML 2026 Conference Submission");
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "paper_frame requires a non-empty 'title'".to_string())?;
    let authors = args
        .get("authors")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Anonymous Authors");
    let is_acl = venue::venue_is_acl_family(venue_label);
    let venue_family = venue::venue_family_for_label(venue_label);
    let stage = args
        .get("stage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("submission");
    let paper_type = args
        .get("paper_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if is_acl { "long" } else { "regular" });
    let track = args
        .get("track")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let default_palette = if is_acl { Some("acl") } else { None };
    let palette = PalettePreset::from_name(
        args.get("palette")
            .and_then(Value::as_str)
            .or(default_palette),
    );
    let catalogue = venue::shipped_catalogue();
    let label_match = venue::resolve_label_edition_match(venue_label, &catalogue);
    let matched_edition = label_match.as_ref().map(|(ed, _)| ed.clone());
    let exact_pinned_match = label_match.as_ref().is_some_and(|(_, exact)| *exact);

    let two_column = args
        .get("two_column")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| venue::venue_is_two_column(venue_label));
    let page_limit = args
        .get("page_limit")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            venue::venue_page_limit(
                matched_edition.as_ref(),
                venue_label,
                Some(paper_type),
                stage,
            )
        });
    let max_total_pages = if exact_pinned_match {
        venue::venue_max_total_pages(matched_edition.as_ref(), stage)
    } else {
        None
    };

    // Handle bibliography: copy `bib_path` into `<project_dir>/refs.bib` if supplied,
    // or detect existing `refs.bib` in workspace/project_dir.
    let target_bib = project_dir.join("refs.bib");
    if let Some(raw_bib) = args
        .get("bib_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let src_bib = resolve_confined_path(workspace, raw_bib)?;
        if !src_bib.is_file() {
            return Err(format!("bib_path not found: {}", src_bib.display()));
        }
        if src_bib != target_bib {
            std::fs::copy(&src_bib, &target_bib)
                .map_err(|e| format!("failed to copy bib_path to refs.bib: {e}"))?;
        }
    } else if !target_bib.is_file() {
        let ws_bib = workspace.join("refs.bib");
        if ws_bib.is_file() {
            let _ = std::fs::copy(&ws_bib, &target_bib);
        } else {
            let _ = std::fs::write(&target_bib, "% BibTeX entries for this paper\n");
        }
    }
    let bib_content = std::fs::read_to_string(&target_bib).unwrap_or_default();
    let mut bib_keys: Vec<String> = gates::bib_keys(&bib_content).into_iter().collect();
    bib_keys.sort();

    // Abstract file (sections/abstract.tex)
    let abstract_path = sections_dir.join("abstract.tex");
    if let Some(abs_text) = args
        .get("abstract")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        std::fs::write(&abstract_path, abs_text)
            .map_err(|e| format!("failed to write abstract.tex: {e}"))?;
    } else if !abstract_path.is_file() {
        std::fs::write(
            &abstract_path,
            "% Replace with a crisp 150-210 word single-paragraph abstract (write last, after Method & Experiments).\n",
        )
        .map_err(|e| format!("failed to create starter abstract.tex: {e}"))?;
    }

    // Venue-aware default sections (matching official venue requirements & exempt tail placement)
    let default_sections: Vec<(&str, &str)> = if is_acl {
        vec![
            ("introduction", "Introduction"),
            ("related_work", "Related Work"),
            ("method", "Method"),
            ("experiments", "Experiments"),
            ("conclusion", "Conclusion"),
            ("limitations", "Limitations"),
            ("ethics", "Ethics Statement"),
        ]
    } else if exact_pinned_match && venue_family == "icml" {
        vec![
            ("introduction", "Introduction"),
            ("related_work", "Related Work"),
            ("method", "Method"),
            ("experiments", "Experiments"),
            ("limitations", "Limitations"),
            ("conclusion", "Conclusion"),
            ("impact_statement", "Impact Statement"),
            ("ai_disclosure", "AI Disclosure Statement"),
        ]
    } else if exact_pinned_match && venue_family == "iclr" {
        vec![
            ("introduction", "Introduction"),
            ("related_work", "Related Work"),
            ("method", "Method"),
            ("experiments", "Experiments"),
            ("limitations", "Limitations"),
            ("conclusion", "Conclusion"),
            ("ai_use_statement", "AI use statement"),
        ]
    } else if exact_pinned_match
        && venue_family == "cvpr"
        && stage.eq_ignore_ascii_case("submission")
    {
        vec![
            ("introduction", "Introduction"),
            ("related_work", "Related Work"),
            ("method", "Method"),
            ("experiments", "Experiments"),
            ("limitations", "Limitations"),
            ("conclusion", "Conclusion"),
            ("llm_usage_statement", "LLM Usage Statement"),
        ]
    } else {
        vec![
            ("introduction", "Introduction"),
            ("related_work", "Related Work"),
            ("method", "Method"),
            ("experiments", "Experiments"),
            ("limitations", "Limitations"),
            ("conclusion", "Conclusion"),
        ]
    };
    let sections: Vec<(String, String)> =
        if let Some(arr) = args.get("sections").and_then(Value::as_array) {
            let parsed: Vec<(String, String)> = arr
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        let id = s
                            .trim()
                            .to_lowercase()
                            .replace([' ', '-'], "_")
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect::<String>();
                        if id.is_empty() {
                            None
                        } else {
                            Some((id, s.trim().to_string()))
                        }
                    } else {
                        let id = item.get("id").and_then(Value::as_str)?.trim().to_string();
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .trim()
                            .to_string();
                        (!id.is_empty()).then_some((id, title))
                    }
                })
                .filter(|(id, _)| id != "abstract")
                .collect();
            if parsed.is_empty() {
                default_sections
                    .into_iter()
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect()
            } else {
                parsed
            }
        } else {
            default_sections
                .into_iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };

    let exempt_norm: HashSet<String> =
        venue::venue_exempt_headings(venue_label, matched_edition.as_ref())
            .into_iter()
            .map(|h| {
                h.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase()
            })
            .collect();

    let mut body_lines = Vec::new();
    let mut section_files = Vec::new();
    let mut blueprints = serde_json::Map::new();
    blueprints.insert(
        "title".into(),
        json!(writing_craft::section_writing_blueprint(
            "title",
            venue_label
        )),
    );
    blueprints.insert(
        "abstract".into(),
        json!(writing_craft::section_writing_blueprint(
            "abstract",
            venue_label
        )),
    );
    for (sid, stitle) in &sections {
        let sec_file = sections_dir.join(format!("{sid}.tex"));
        if !sec_file.is_file() {
            let _ = std::fs::write(
                &sec_file,
                format!("% Write the LaTeX body for {stitle} here (no \\section heading).\n"),
            );
        }
        let norm_title = stitle
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let is_unnumbered_exempt = exempt_norm.contains(&norm_title);
        if is_unnumbered_exempt {
            body_lines.push(format!(
                "\\section*{{{stitle}}}\n\\label{{sec:{sid}}}\n\\input{{sections/{sid}.tex}}"
            ));
        } else {
            body_lines.push(format!(
                "\\section{{{stitle}}}\n\\label{{sec:{sid}}}\n\\input{{sections/{sid}.tex}}"
            ));
        }
        section_files.push(rel_display(workspace, &sec_file));
        blueprints.insert(
            sid.clone(),
            json!(writing_craft::section_writing_blueprint(sid, venue_label)),
        );
    }

    // Resolve official venue kit (supports ALL 8 CCF-A families, not only acl.sty!)
    let fetch_official_kit = args
        .get("fetch_official_kit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kit_dir_arg = args.get("kit_dir").and_then(Value::as_str);
    let kit_install = resolve_and_install_venue_kit(
        workspace,
        &project_dir,
        matched_edition.as_ref(),
        kit_dir_arg,
        fetch_official_kit,
        true,
    )?;

    let bib_style = if is_acl && project_dir.join("acl_natbib.bst").is_file() {
        "acl_natbib"
    } else if venue::venue_uses_author_year(venue_label) {
        "plainnat"
    } else {
        "unsrtnat"
    };
    let bib_block = format!("\\bibliographystyle{{{bib_style}}}\n\\bibliography{{refs}}");
    let extra_preamble = figures::figure_preamble_packages(palette);
    let clean_title = title.replace(['{', '}'], "");

    let (main_tex, official_kit_used) = if let Some(mut kit_val) = kit_install.kit_value.clone() {
        if let Some(m) = kit_val.as_object_mut() {
            m.insert("stage".into(), json!(stage));
            if let Some(tr) = track {
                if let Some(opt) = m
                    .get("tracks")
                    .and_then(|t| t.get(tr))
                    .and_then(|t| t.get("option"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    m.insert("track_option".into(), json!(opt));
                }
            }
        }
        match venue::frame_main_tex(
            venue_family,
            &kit_val,
            &clean_title,
            authors,
            "\\input{sections/abstract.tex}",
            &body_lines.join("\n\n"),
            "refs",
            &extra_preamble,
        ) {
            Ok(framed) => (framed, true),
            Err(_) => (
                venue::frame_fallback_ccfa_tex(
                    venue_label,
                    &clean_title,
                    authors,
                    "\\input{sections/abstract.tex}",
                    &body_lines.join("\n\n"),
                    &bib_block,
                    &extra_preamble,
                    two_column,
                ),
                false,
            ),
        }
    } else {
        (
            venue::frame_fallback_ccfa_tex(
                venue_label,
                &clean_title,
                authors,
                "\\input{sections/abstract.tex}",
                &body_lines.join("\n\n"),
                &bib_block,
                &extra_preamble,
                two_column,
            ),
            false,
        )
    };

    let main_path = project_dir.join("main.tex");
    std::fs::write(&main_path, main_tex).map_err(|e| format!("failed to write main.tex: {e}"))?;
    let meta = json!({
        "venue": venue_label,
        "venue_family": venue_family,
        "edition_id": matched_edition.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
        "entry_tex": "main.tex",
        "is_acl_family": is_acl,
        "stage": stage,
        "paper_type": paper_type,
        "track": track,
        "two_column": two_column,
        "page_limit": page_limit,
        "max_total_pages": max_total_pages,
        "palette": palette,
        "official_kit_used": official_kit_used,
        "official_kit_verified": kit_install.hash_verified,
        "kit_source": kit_install.kit_source,
    });
    let _ = std::fs::write(
        project_dir.join(".tofu_paper_meta.json"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    );

    // Persist an empirical CCF-A exemplar dossier (from the 22-paper Best/Outstanding/Oral
    // contract) so drafting, 4-category figure design, auditing, and panel review share one bar.
    let abs_seed = std::fs::read_to_string(&abstract_path).unwrap_or_default();
    let exemplar_brief =
        exemplar_study::build_exemplar_craft_brief(title, &abs_seed, venue_label, &[]);
    let dossier_path = project_dir.join(".tofu/paper_exemplar_dossier.json");
    if let Some(parent) = dossier_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        &dossier_path,
        serde_json::to_string_pretty(&exemplar_brief).unwrap_or_default(),
    );

    Ok(json!({
        "ok": true,
        "project_dir": rel_display(workspace, &project_dir),
        "main_tex": rel_display(workspace, &main_path),
        "refs_bib": rel_display(workspace, &target_bib),
        "bib_keys": bib_keys,
        "venue": venue_label,
        "venue_family": venue_family,
        "edition_id": matched_edition.as_ref().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
        "stage": stage,
        "paper_type": paper_type,
        "page_limit": page_limit,
        "max_total_pages": max_total_pages,
        "two_column": two_column,
        "official_kit_used": official_kit_used,
        "official_kit_verified": kit_install.hash_verified,
        "kit_source": kit_install.kit_source,
        "kit_note": kit_install.note,
        "abstract_file": rel_display(workspace, &abstract_path),
        "section_files": section_files,
        "writing_blueprints": blueprints,
        "exemplar_dossier_path": rel_display(workspace, &dossier_path),
        "exemplar_craft_targets": exemplar_brief["craft_targets"],
        "four_figure_categories": exemplar_brief["four_figure_categories"],
        "next_step_hint": if is_acl {
            "1) Inspect `four_figure_categories` and design figures across Problem/Mechanism/Method/Results via `paper_figure(action='workshop'|'render_html'|'render_spec')`; use `find_assets` for sourced visuals and keep labels vector (supporting real Computer Modern LaTeX math via `{{MATH:...}}`), main table via `paper_table`, and algorithm/takeaway via `paper_algorithm`. 2) NEVER invent bibliography entries — cite ONLY keys in `bib_keys`. 3) Draft sections in scientist order (method -> experiments -> introduction -> related_work -> conclusion -> limitations -> ethics -> abstract); keep Abstract <=215 printed words with <=4 headline numbers and 0 \\textbf/\\texttt/p-values; Limitations & Ethics Statement are emitted unnumbered after body-end so they do not count against the ACL page limit. 4) Run `paper_compile` + `paper_audit` and fix every craft, figure-coverage, overlap, or venue finding. To port an existing paper to another conference later, use `paper_switch_venue`."
        } else {
            "1) Inspect `four_figure_categories` and design CCF-A figures across Problem/Mechanism/Method/Results via `paper_figure(action='workshop'|'render_html'|'render_spec')`; use `find_assets` for sourced visuals and keep labels vector (with `{{MATH:...}}` real LaTeX math), main table via `paper_table`, and algorithm/takeaway via `paper_algorithm`. 2) NEVER overwrite `refs.bib` with invented references — cite ONLY keys listed in `bib_keys`. 3) Draft sections in scientist order (method -> experiments -> introduction -> related_work -> limitations -> conclusion -> abstract); avoid experiment-log prose dumps, slash-crammed microscopic tables, and spacing hacks. 4) Compile & visually inspect via `paper_compile`, then verify CCF-A readiness via `paper_audit`. To port an existing paper to another conference later, use `paper_switch_venue`."
        }
    })
    .to_string())
}

// ── 1b. `paper_switch_venue` ─────────────────────────────────────────────

fn collect_project_child_tex_files(project_dir: &Path, main_rel: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let norm_main = main_rel.replace('\\', "/");
    seen.insert(norm_main.clone());

    if let Ok((expanded, _)) =
        tofu_paper::tex_diagnostics::expand_entry_sources(project_dir, main_rel)
    {
        for (idx, (rel, raw, _)) in expanded.into_iter().enumerate() {
            let norm = rel.replace('\\', "/");
            if idx == 0 || !seen.insert(norm.clone()) {
                continue;
            }
            out.push((norm, raw));
        }
    }
    for sub in ["sections", "tables"] {
        let dir = project_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "tex"))
                .collect();
            paths.sort();
            for p in paths {
                let rel = p
                    .strip_prefix(project_dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                if seen.insert(rel.clone()) {
                    if let Ok(raw) = std::fs::read_to_string(&p) {
                        out.push((rel, raw));
                    }
                }
            }
        }
    }
    out
}

fn find_stale_venue_files_in_dir(
    project_dir: &Path,
    target_family: &str,
    target_edition: Option<&Value>,
    catalogue: &Value,
) -> Vec<String> {
    let mut stale = Vec::new();
    if let Ok(entries) = std::fs::read_dir(project_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if venue_migrate::is_stale_venue_style_filename(
                    name,
                    target_family,
                    target_edition,
                    catalogue,
                ) {
                    stale.push(name.to_string());
                }
            }
        }
    }
    stale.sort();
    stale
}

fn backup_file_into(src_root: &Path, backup_root: &Path, rel: &str) -> Result<(), String> {
    let src = src_root.join(rel);
    if !src.is_file() {
        return Ok(());
    }
    let dst = backup_root.join(rel);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create backup dir for {rel}: {e}"))?;
    }
    std::fs::copy(&src, &dst).map_err(|e| format!("failed to back up {rel}: {e}"))?;
    Ok(())
}

fn run_paper_switch_venue_rollback(
    workspace: &Path,
    project_dir: &Path,
    args: &Value,
) -> Result<String, String> {
    let mig_root = project_dir.join(".tofu").join("venue_migrations");
    let history_path = mig_root.join("history.json");
    let requested_id = args
        .get("migration_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let migration_id = match requested_id {
        Some(id) => id,
        None => {
            let hist: Value = std::fs::read_to_string(&history_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!([]));
            hist.as_array()
                .and_then(|a| a.last())
                .and_then(|row| row["migration_id"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    "no venue migration history found in .tofu/venue_migrations/history.json"
                        .to_string()
                })?
        }
    };
    if migration_id.contains('/') || migration_id.contains('\\') || migration_id.contains("..") {
        return Err(format!("invalid migration_id {migration_id:?}"));
    }

    let mig_dir = mig_root.join(&migration_id);
    let receipt_path = mig_dir.join("migration_receipt.json");
    let backup_dir = mig_dir.join("backup");
    if !backup_dir.is_dir() {
        return Err(format!(
            "backup snapshot not found for migration '{migration_id}'"
        ));
    }
    let receipt: Value = std::fs::read_to_string(&receipt_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));

    // 1. Remove files that were newly created by the migration (installed kit files, split supplementary.tex)
    let mut removed_created = Vec::new();
    if let Some(created) = receipt.get("newly_created_files").and_then(Value::as_array) {
        for item in created.iter().filter_map(Value::as_str) {
            if item.is_empty() || item.contains("..") || item.starts_with('/') {
                continue;
            }
            let target = project_dir.join(item);
            if target.is_file() && !backup_dir.join(item).is_file() {
                let _ = std::fs::remove_file(&target);
                removed_created.push(item.to_string());
            }
        }
    }

    // 2. Restore every backed-up file verbatim
    fn restore_rec(
        backup_root: &Path,
        cur: &Path,
        project_dir: &Path,
        restored: &mut Vec<String>,
    ) -> Result<(), String> {
        let entries =
            std::fs::read_dir(cur).map_err(|e| format!("failed reading backup dir: {e}"))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                restore_rec(backup_root, &p, project_dir, restored)?;
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(backup_root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let dst = project_dir.join(&rel);
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("failed to create restore dir for {rel}: {e}"))?;
                }
                std::fs::copy(&p, &dst).map_err(|e| format!("failed to restore {rel}: {e}"))?;
                restored.push(rel);
            }
        }
        Ok(())
    }
    let mut restored_files = Vec::new();
    restore_rec(&backup_dir, &backup_dir, project_dir, &mut restored_files)?;
    restored_files.sort();

    // If `.tofu_paper_meta.json` did not exist before migration, remove the one created by switch
    if receipt["meta_existed_before"].as_bool() == Some(false)
        && !backup_dir.join(".tofu_paper_meta.json").is_file()
    {
        let _ = std::fs::remove_file(project_dir.join(".tofu_paper_meta.json"));
    }

    Ok(json!({
        "ok": true,
        "action": "rollback",
        "project_dir": rel_display(workspace, project_dir),
        "migration_id": migration_id,
        "restored_files": restored_files,
        "removed_created_files": removed_created,
        "restored_source_venue": receipt.get("source_venue").cloned().unwrap_or(Value::Null),
    })
    .to_string())
}

fn run_paper_switch_venue(workspace: &Path, args: &Value) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("switch")
        .trim()
        .to_ascii_lowercase();
    let catalogue = venue::shipped_catalogue();

    if action == "list_venues" || action == "list" {
        let mut out = venue_migrate::list_supported_venues(&catalogue);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("ok".into(), json!(true));
            obj.insert("action".into(), json!("list_venues"));
        }
        return Ok(out.to_string());
    }

    let raw_dir = args
        .get("project_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let project_dir = resolve_confined_path(workspace, raw_dir)?;
    if !project_dir.is_dir() {
        return Err(format!(
            "project_dir does not exist: {} (point `project_dir` at an existing paper directory)",
            project_dir.display()
        ));
    }

    if action == "rollback" || action == "revert" {
        return run_paper_switch_venue_rollback(workspace, &project_dir, args);
    }

    if !matches!(action.as_str(), "switch" | "plan" | "dry_run") {
        return Err(format!(
            "paper_switch_venue unsupported action '{action}'; expected 'switch', 'plan', 'rollback', or 'list_venues'"
        ));
    }
    let dry_run = action == "plan" || action == "dry_run";

    let target_venue = args
        .get("target_venue")
        .or_else(|| args.get("venue"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_switch_venue requires 'target_venue' (e.g. 'ICML 2027', 'ACL 2027', 'ARR', 'NeurIPS 2026', 'ICLR 2027', 'COLM 2026', 'CVPR 2027', 'AAAI 2027', 'IJCAI 2027')"
                .to_string()
        })?;
    let target_year = args
        .get("target_year")
        .or_else(|| args.get("venue_year"))
        .filter(|v| !v.is_null());
    let stage = args
        .get("stage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("submission")
        .to_string();
    let paper_type = args
        .get("paper_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let track = args
        .get("track")
        .or_else(|| args.get("venue_track"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let draft_on = args
        .get("draft_on")
        .or_else(|| args.get("template_draft_on"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let adapt_floats = args
        .get("adapt_floats")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let split_appendix = args
        .get("split_appendix_for_strict_venues")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let prune_old_venue_files = args
        .get("prune_old_venue_files")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let fetch_official_kit = args
        .get("fetch_official_kit")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let allow_fallback_on_offline = args
        .get("allow_fallback_on_offline")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let kit_dir_arg = args.get("kit_dir").and_then(Value::as_str);
    let authors_override = args
        .get("authors")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let palette = args
        .get("palette")
        .and_then(Value::as_str)
        .map(|s| PalettePreset::from_name(Some(s)));

    // Resolve target profile early so invalid venues / unpinned future years refuse cleanly before touching disk!
    let (target_profile, target_edition) = venue_migrate::resolve_target_profile(
        target_venue,
        target_year,
        &stage,
        paper_type.as_deref(),
        track.as_deref(),
        draft_on.as_deref(),
        &catalogue,
    )
    .map_err(|e| e.to_string())?;

    // Resolve entry `.tex` file (explicit `main_file`, `.tofu_paper_meta.json["entry_tex"]`, or `main.tex`)
    let meta = load_paper_meta(&project_dir);
    let meta_existed_before = project_dir.join(".tofu_paper_meta.json").is_file();
    let main_rel_owned = args
        .get("main_file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| tofu_paper::tex_diagnostics::declared_entry_tex(&meta))
        .unwrap_or_else(|| "main.tex".to_string());
    let main_rel = validate_main_file(&project_dir, &main_rel_owned)?;
    let main_path = project_dir.join(main_rel);
    let main_tex_raw = std::fs::read_to_string(&main_path)
        .map_err(|e| format!("failed to read {}: {e}", main_path.display()))?;
    let child_files = collect_project_child_tex_files(&project_dir, main_rel);
    let stale_venue_files = find_stale_venue_files_in_dir(
        &project_dir,
        &target_profile.family,
        target_edition.as_ref(),
        &catalogue,
    );
    let main_body_graphics = extract_main_body_graphic_paths(&project_dir, &main_path);

    // For dry-run `plan`, check whether official kit is already available locally without modifying disk
    if dry_run {
        let local_kit_present = target_edition.as_ref().is_some_and(|ed| {
            edition_files_verified_in_dir(&project_dir, ed)
                || ed.get("id").and_then(Value::as_str).is_some_and(|id| {
                    edition_files_verified_in_dir(
                        &project_dir.join(".tofu").join("venue_kits").join(id),
                        ed,
                    )
                })
                || ed
                    .get("main_style_file")
                    .and_then(Value::as_str)
                    .is_some_and(|f| project_dir.join(f).is_file())
        });
        let opts = MigrationOptions {
            stage: stage.clone(),
            paper_type: paper_type.clone(),
            track: track.clone(),
            draft_on: draft_on.clone(),
            palette,
            authors_override,
            adapt_floats,
            split_appendix_for_strict_venues: split_appendix,
            official_kit: if local_kit_present {
                target_edition.clone()
            } else {
                None
            },
        };
        let planned = venue_migrate::migrate_manuscript(
            &main_tex_raw,
            &child_files,
            (!meta.is_null()).then_some(&meta),
            target_venue,
            target_year,
            &opts,
            &catalogue,
        )
        .map_err(|e| e.to_string())?;
        let col_changed = planned.geometry_delta["column_layout_changed"]
            .as_bool()
            .unwrap_or(false);
        let figures_to_reinspect: Vec<String> = if col_changed {
            main_body_graphics
        } else {
            Vec::new()
        };
        return Ok(json!({
            "ok": true,
            "action": "plan",
            "dry_run": true,
            "project_dir": rel_display(workspace, &project_dir),
            "main_file": main_rel,
            "source_venue": planned.source_venue,
            "source_family": planned.source_family,
            "target_profile": planned.target_profile,
            "official_kit_locally_available": local_kit_present,
            "geometry_delta": planned.geometry_delta,
            "page_limit_delta": planned.page_limit_delta,
            "preserved_user_preamble_lines": planned.preserved_user_preamble_lines,
            "stripped_forbidden_packages": planned.stripped_forbidden_packages,
            "added_macro_shims": planned.added_macro_shims,
            "section_reconciliations": planned.section_reconciliations,
            "float_adaptations": planned.float_adaptations,
            "child_files_to_adapt": planned.adapted_child_files.iter().map(|(p, _)| p).collect::<Vec<_>>(),
            "stale_venue_files_to_archive": stale_venue_files,
            "will_split_appendix_to_supplementary": planned.supplementary_tex.is_some(),
            "figures_to_reinspect": figures_to_reinspect,
            "manual_followups": planned.manual_followups,
            "next_step_hint": "Call `paper_switch_venue` with `action='switch'` to apply this migration atomically with a reversible backup snapshot."
        })
        .to_string());
    }

    // ── Execute atomic reversible switch ──
    let migration_id = format!(
        "mig-{}-{}",
        now_millis_studio(),
        target_profile
            .edition_id
            .as_deref()
            .unwrap_or(target_profile.family.as_str())
    );
    let mig_root = project_dir.join(".tofu").join("venue_migrations");
    let mig_dir = mig_root.join(&migration_id);
    let backup_dir = mig_dir.join("backup");
    let archived_sec_dir = mig_dir.join("archived_sections");
    std::fs::create_dir_all(&backup_dir)
        .map_err(|e| format!("failed to create migration backup dir: {e}"))?;

    // Snapshot files before mutating anything
    backup_file_into(&project_dir, &backup_dir, main_rel)?;
    backup_file_into(&project_dir, &backup_dir, ".tofu_paper_meta.json")?;
    for (rel, _) in &child_files {
        backup_file_into(&project_dir, &backup_dir, rel)?;
    }
    for stale in &stale_venue_files {
        backup_file_into(&project_dir, &backup_dir, stale)?;
    }

    // Track pre-existing files so rollback knows which newly installed files to remove
    let pre_existing_files: HashSet<String> = std::fs::read_dir(&project_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();

    // Resolve & install target official kit (or honest fallback when offline)
    let kit_install = resolve_and_install_venue_kit(
        workspace,
        &project_dir,
        target_edition.as_ref(),
        kit_dir_arg,
        fetch_official_kit,
        allow_fallback_on_offline,
    )?;

    let opts = MigrationOptions {
        stage: stage.clone(),
        paper_type: paper_type.clone(),
        track: track.clone(),
        draft_on: draft_on.clone(),
        palette,
        authors_override,
        adapt_floats,
        split_appendix_for_strict_venues: split_appendix,
        official_kit: kit_install.kit_value.clone(),
    };
    let migrated = venue_migrate::migrate_manuscript(
        &main_tex_raw,
        &child_files,
        (!meta.is_null()).then_some(&meta),
        target_venue,
        target_year,
        &opts,
        &catalogue,
    )
    .map_err(|e| e.to_string())?;

    let mut newly_created_files: Vec<String> = kit_install
        .installed_files
        .iter()
        .filter(|f| !pre_existing_files.contains(*f))
        .cloned()
        .collect();

    // Archive stale old-venue `.sty` / `.bst` / `.cls` files out of `project_dir` (already copied into backup!)
    let mut archived_old_venue_files = Vec::new();
    if prune_old_venue_files {
        for stale in &stale_venue_files {
            if kit_install
                .installed_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case(stale))
            {
                continue;
            }
            let stale_path = project_dir.join(stale);
            if stale_path.is_file() {
                let _ = std::fs::remove_file(&stale_path);
                archived_old_venue_files.push(stale.clone());
            }
        }
    }

    // Write archived prior-venue sections losslessly
    let mut archived_section_paths = Vec::new();
    if !migrated.archived_sections.is_empty() {
        std::fs::create_dir_all(&archived_sec_dir)
            .map_err(|e| format!("failed to create archived_sections dir: {e}"))?;
        for (fname, content) in &migrated.archived_sections {
            let p = archived_sec_dir.join(fname);
            std::fs::write(&p, content)
                .map_err(|e| format!("failed writing archived section {fname}: {e}"))?;
            archived_section_paths.push(rel_display(workspace, &p));
        }
    }

    // Write migrated `main.tex`, adapted child `.tex` files, and optional `supplementary.tex`
    std::fs::write(&main_path, &migrated.new_main_tex)
        .map_err(|e| format!("failed writing migrated {}: {e}", main_path.display()))?;
    let mut modified_child_paths = Vec::new();
    for (rel, content) in &migrated.adapted_child_files {
        let p = project_dir.join(rel);
        std::fs::write(&p, content)
            .map_err(|e| format!("failed writing adapted child file {rel}: {e}"))?;
        modified_child_paths.push(rel.clone());
    }
    let mut supplementary_rel: Option<String> = None;
    if let Some(ref supp_tex) = migrated.supplementary_tex {
        let supp_path = project_dir.join("supplementary.tex");
        if supp_path.is_file() {
            backup_file_into(&project_dir, &backup_dir, "supplementary.tex")?;
        } else {
            newly_created_files.push("supplementary.tex".to_string());
        }
        std::fs::write(&supp_path, supp_tex)
            .map_err(|e| format!("failed writing supplementary.tex: {e}"))?;
        supplementary_rel = Some(rel_display(workspace, &supp_path));
    }

    let submission_ready = migrated.official_kit_used
        && kit_install.hash_verified
        && migrated.target_profile.submission_ready_if_official_kit;
    let eff_palette = palette.unwrap_or_else(|| {
        if migrated.target_profile.family == "acl" {
            PalettePreset::Acl
        } else {
            PalettePreset::Editorial
        }
    });

    // Update `.tofu_paper_meta.json` cleanly (preserving real author info for future camera_ready switch!)
    let preserved_authors = meta
        .get("preserved_authors")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().contains("anonymous"))
        .map(str::to_string)
        .or_else(|| {
            (!migrated
                .preserved_authors
                .to_ascii_lowercase()
                .contains("anonymous"))
            .then(|| migrated.preserved_authors.clone())
        });
    let new_meta = json!({
        "venue": migrated.target_profile.venue_label,
        "venue_family": migrated.target_profile.family,
        "edition_id": migrated.target_profile.edition_id,
        "year": migrated.target_profile.year,
        "entry_tex": main_rel,
        "is_acl_family": migrated.target_profile.family == "acl",
        "stage": migrated.target_profile.stage,
        "paper_type": migrated.target_profile.paper_type,
        "track": migrated.target_profile.track,
        "two_column": migrated.target_profile.geometry.two_column,
        "page_limit": migrated.target_profile.page_limit,
        "max_total_pages": migrated.target_profile.max_total_pages,
        "palette": eff_palette,
        "official_kit_used": migrated.official_kit_used,
        "official_kit_verified": kit_install.hash_verified,
        "kit_source": kit_install.kit_source,
        "submission_ready": submission_ready,
        "draft_label": migrated.target_profile.draft_label,
        "previous_venue": migrated.source_venue,
        "preserved_authors": preserved_authors,
        "last_migration_id": migration_id,
    });
    std::fs::write(
        project_dir.join(".tofu_paper_meta.json"),
        serde_json::to_string_pretty(&new_meta).unwrap_or_default(),
    )
    .map_err(|e| format!("failed to update .tofu_paper_meta.json: {e}"))?;

    // Refresh exemplar dossier & update iteration ledger target venue so `paper_panel_review` calibrates immediately!
    let new_abs =
        std::fs::read_to_string(project_dir.join("sections/abstract.tex")).unwrap_or_default();
    let exemplar_brief = exemplar_study::build_exemplar_craft_brief(
        &migrated.target_profile.venue_label,
        &new_abs,
        &migrated.target_profile.venue_label,
        &[],
    );
    let dossier_path = project_dir.join(".tofu/paper_exemplar_dossier.json");
    if let Some(parent) = dossier_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        &dossier_path,
        serde_json::to_string_pretty(&exemplar_brief).unwrap_or_default(),
    );
    let ledger_path = project_dir.join(".tofu/paper_iteration_ledger.json");
    if ledger_path.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&ledger_path) {
            if let Ok(mut lv) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = lv.as_object_mut() {
                    obj.insert("venue".into(), json!(migrated.target_profile.venue_label));
                    let _ = std::fs::write(
                        &ledger_path,
                        serde_json::to_string_pretty(&lv).unwrap_or_default(),
                    );
                }
            }
        }
    }

    // Immediate post-switch deterministic verification (venue conformance + LaTeX syntax)
    let post_children = collect_project_child_tex_files(&project_dir, main_rel);
    let venue_conformance = venue::audit_venue_conformance(
        &migrated.target_profile.venue_label,
        &migrated.target_profile.stage,
        Some(&migrated.target_profile.paper_type),
        &migrated.new_main_tex,
        &post_children,
        None,
        None,
        &catalogue,
    );
    let syntax_errors = gates::latex_syntax_errors(&migrated.new_main_tex);

    let col_changed = migrated.geometry_delta["column_layout_changed"]
        .as_bool()
        .unwrap_or(false);
    let figures_to_reinspect: Vec<Value> = if col_changed {
        main_body_graphics
            .iter()
            .map(|g| {
                json!({
                    "asset": g,
                    "target_columnwidth_cm": migrated.target_profile.geometry.columnwidth_cm,
                    "target_textwidth_cm": migrated.target_profile.geometry.textwidth_cm,
                    "hint": format!("paper_figure(action='inspect', path='{}/{}', wide={})", rel_display(workspace, &project_dir), g, migrated.target_profile.geometry.two_column)
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let receipt = json!({
        "schema": venue_migrate::VENUE_MIGRATION_SCHEMA,
        "migration_id": migration_id,
        "timestamp_ms": now_millis_studio(),
        "project_dir": rel_display(workspace, &project_dir),
        "main_file": main_rel,
        "meta_existed_before": meta_existed_before,
        "source_venue": migrated.source_venue,
        "source_family": migrated.source_family,
        "target_venue": migrated.target_profile.venue_label,
        "target_edition_id": migrated.target_profile.edition_id,
        "official_kit_used": migrated.official_kit_used,
        "official_kit_verified": kit_install.hash_verified,
        "kit_source": kit_install.kit_source,
        "submission_ready": submission_ready,
        "newly_created_files": newly_created_files,
        "modified_child_files": modified_child_paths,
        "archived_old_venue_files": archived_old_venue_files,
        "archived_section_files": archived_section_paths,
        "supplementary_tex": supplementary_rel,
        "geometry_delta": migrated.geometry_delta,
        "page_limit_delta": migrated.page_limit_delta,
    });
    let _ = std::fs::write(
        mig_dir.join("migration_receipt.json"),
        serde_json::to_string_pretty(&receipt).unwrap_or_default(),
    );
    let history_path = mig_root.join("history.json");
    let mut history: Vec<Value> = std::fs::read_to_string(&history_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    history.push(json!({
        "migration_id": migration_id,
        "timestamp_ms": now_millis_studio(),
        "source_venue": migrated.source_venue,
        "target_venue": migrated.target_profile.venue_label,
        "target_edition_id": migrated.target_profile.edition_id,
        "official_kit_used": migrated.official_kit_used,
        "submission_ready": submission_ready,
    }));
    let _ = std::fs::write(
        &history_path,
        serde_json::to_string_pretty(&history).unwrap_or_default(),
    );

    let mut manual_followups = migrated.manual_followups;
    if let Some(note) = kit_install.note.clone() {
        manual_followups.push(note);
    }

    Ok(json!({
        "ok": syntax_errors.is_empty(),
        "action": "switch",
        "migration_id": migration_id,
        "backup_dir": rel_display(workspace, &backup_dir),
        "project_dir": rel_display(workspace, &project_dir),
        "main_file": main_rel,
        "source_venue": migrated.source_venue,
        "source_family": migrated.source_family,
        "target_profile": migrated.target_profile,
        "official_kit_used": migrated.official_kit_used,
        "official_kit_verified": kit_install.hash_verified,
        "kit_source": kit_install.kit_source,
        "kit_note": kit_install.note,
        "installed_kit_files": kit_install.installed_files,
        "submission_ready": submission_ready,
        "geometry_delta": migrated.geometry_delta,
        "page_limit_delta": migrated.page_limit_delta,
        "preserved_user_preamble_lines": migrated.preserved_user_preamble_lines,
        "stripped_forbidden_packages": migrated.stripped_forbidden_packages,
        "added_macro_shims": migrated.added_macro_shims,
        "section_reconciliations": migrated.section_reconciliations,
        "float_adaptations": migrated.float_adaptations,
        "modified_child_files": modified_child_paths,
        "archived_old_venue_files": archived_old_venue_files,
        "archived_section_files": archived_section_paths,
        "supplementary_tex": supplementary_rel,
        "figures_to_reinspect": figures_to_reinspect,
        "post_switch_syntax_errors": syntax_errors,
        "post_switch_venue_conformance": venue_conformance,
        "manual_followups": manual_followups,
        "rollback_hint": format!("Call paper_switch_venue(project_dir='{}', action='rollback', migration_id='{migration_id}') to restore the exact pre-switch snapshot.", rel_display(workspace, &project_dir)),
        "next_step_hint": "1) Run `paper_compile` to verify clean typesetting, page count vs new `page_limit`, and visual contact sheet. 2) Address every item in `manual_followups` and `post_switch_venue_conformance.errors` (e.g. NeurIPS Checklist answers, AI/Impact statements, or page-budget trim/expansion). 3) Re-inspect any figures listed in `figures_to_reinspect`, run `paper_audit`, and re-run `paper_panel_review` against the new conference bar."
    })
    .to_string())
}

// ── 2. `paper_figure` ────────────────────────────────────────────────────

#[cfg(test)]
fn run_paper_figure(
    workspace: &Path,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let ctx = PaperStudioContext {
        workspace,
        owner_user_id: 1,
        session_role: SessionRole::Unspecified,
        fallback_approval_roots: &[],
        media_provider: None,
        panel_ctx: None,
    };
    run_paper_figure_with_context(&ctx, args)
}

fn extract_figure_input_path(args: &Value) -> Option<&str> {
    args.get("path")
        .or_else(|| args.get("file_path"))
        .or_else(|| args.get("figure_path"))
        .or_else(|| args.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn build_figure_geometry_hints(
    text_overlaps: u64,
    graphic_overlaps: u64,
    embedded_raster_count: usize,
    category_or_role: &str,
) -> Vec<String> {
    let mut hints = Vec::new();
    if text_overlaps > 0 {
        hints.push(format!(
            "{text_overlaps} colliding text bounding-box pair(s): widen bar-pair/label spacing (e.g. >=13px between stacked bar labels) or shorten dense inline annotations."
        ));
    }
    if graphic_overlaps > 0 {
        hints.push(format!(
            "{graphic_overlaps} graphic-over-text overlap(s): ensure dashed vertical gridlines (especially at the 100% axis boundary) or connector strokes do not slice across numeric value labels."
        ));
    }
    if embedded_raster_count > 0
        && matches!(
            category_or_role,
            "result_chart" | "method_architecture" | "method_diagram" | "concept_hero"
        )
    {
        hints.push(format!(
            "{embedded_raster_count} embedded raster image(s) detected in a vector chart/diagram: replace matplotlib imshow() or bitmap heatmaps with pure-vector patches.Rectangle / SVG <rect> cells so embedded_raster_count=0 and graphic_overlaps=0."
        ));
    }
    hints
}

fn run_paper_figure_with_context(
    ctx: &PaperStudioContext<'_>,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let workspace = ctx.workspace;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("render_spec")
        .trim()
        .to_ascii_lowercase();
    let palette = PalettePreset::from_name(args.get("palette").and_then(Value::as_str));

    // Mode 0: Searchable curated 24x24 flat-vector duotone scientific icon catalog (Flaticon/Lucide style)
    if action == "list_icons" || action == "icons" {
        let query = args
            .get("query")
            .or_else(|| args.get("category"))
            .and_then(Value::as_str);
        let matches = figure_studio::search_icons(query);
        let icons: Vec<Value> = matches
            .iter()
            .map(|ic| {
                json!({
                    "id": ic.id,
                    "category": ic.category,
                    "aliases": ic.aliases,
                    "tags": ic.tags,
                })
            })
            .collect();
        let out = json!({
            "ok": true,
            "action": "list_icons",
            "query": query,
            "total_catalog_icons": figure_studio::total_icon_count(),
            "matched_count": icons.len(),
            "tones": ["neutral", "cobalt", "teal", "crimson", "amber", "violet"],
            "macro_syntax": "{{ICON:name[:tone][:size_px]}} (usable inside compose_figure, compose_diagram, render_html, and render_svg)",
            "math_macro_syntax": "{{MATH:<latex>[|<pt>][|<hex>]}} (compiles real Computer Modern LaTeX math into inline vector SVG via latex+dvisvgm)",
            "icons": icons,
        });
        return Ok((out.to_string(), None));
    }

    // Mode 0b: Empirical 4-Category CCF-A Figure Recipes & Blueprint Skeletons (`exemplar_recipes`)
    if action == "exemplar_recipes" || action == "recipes" || action == "blueprints" {
        let out = json!({
            "ok": true,
            "action": "exemplar_recipes",
            "categories": exemplar_study::four_figure_categories(),
            "themes": ["editorial", "nature", "okabe_ito", "acl"],
            "macros": {
                "math": "{{MATH:<latex>[|<pt>][|<hex>]}} -> real Computer Modern vector SVG (zero Unicode math hacks)",
                "icon": "{{ICON:<name>[:<tone>][:<size_px>]}} -> crisp 24x24 flat duotone vector icon"
            },
            "blueprint_panel_kinds": {
                "problem_story": ["worked_contrast", "shift_scatter"],
                "mechanism_explainer": ["token_mask_grid", "equation_contrast", "phase_curve"],
                "method_architecture": ["architecture_schematic"],
                "result_chart": ["line_chart", "bar_chart", "pareto_chart", "heatmap_chart"]
            },
            "usage_hint": "Call paper_figure(action='workshop', out_path='paper/figures/fig1.pdf', category='method_architecture', brief='...') for the full 4-stage autonomous Qiguang-Chen-anchored multi-candidate -> redraw -> visual-jury part recombination -> dual vector PDF + native editable PPTX pipeline, OR call action='compose_figure' for direct typed blueprint rendering."
        });
        return Ok((out.to_string(), None));
    }

    // Mode 0c: Inspect visual exemplar style packs (default: Qiguang Chen first-author pack) & visual jury bars
    if action == "exemplar_pack" || action == "style_pack" {
        let ov = super::paper_figure_workshop::parse_exemplar_override(args);
        let pack = figure_exemplars::resolve_exemplar_pack(Some(&ov));
        let cat = figure_exemplars::normalize_figure_category(
            args.get("category").and_then(Value::as_str),
        );
        let out = json!({
            "ok": true,
            "action": "exemplar_pack",
            "pack": pack,
            "matched_category": cat,
            "matched_papers": figure_exemplars::select_exemplars_for_category(&pack, cat, 4),
            "style_guide": figure_exemplars::format_exemplar_style_guide(&pack, cat),
            "visual_jury_bars": figure_exemplars::visual_jury_bars(),
            "usage_hint": "Run paper_figure(action='workshop', out_path='paper/figures/fig1.pdf', category='...', brief='...', exemplar_pack='qiguang_plus_ccfa_best') for autonomous zero-human-intervention candidate generation, Qiguang-Chen + CCF-A Best/Oral-anchored redraw, multi-model region-level synthesis, dual-channel visual jury sign-off, and dual vector PDF + native editable PPTX output."
        });
        return Ok((out.to_string(), None));
    }

    // Mode 0d: Native editable vector PPTX export from HTML/SVG/Blueprint/DiagramSpec
    if action == "export_pptx" || action == "to_pptx" {
        return super::paper_figure_workshop::run_paper_figure_export_pptx(
            workspace, args, palette,
        );
    }

    // Mode 0e: Standalone Dual-Channel Multi-Model Visual Audit for a figure asset
    if action == "visual_audit" || action == "visual_jury" {
        let raw_in = extract_figure_input_path(args).ok_or_else(|| {
            "paper_figure(action='visual_audit') requires 'path' (or 'file_path' / 'figure_path') pointing to an existing .pdf or .png figure"
                .to_string()
        })?;
        let asset_path = resolve_confined_path(workspace, raw_in)?;
        if !asset_path.is_file() {
            return Err(format!("figure asset not found: {raw_in}"));
        }
        let cat = figure_exemplars::normalize_figure_category(
            args.get("category")
                .or_else(|| args.get("role"))
                .and_then(Value::as_str),
        );
        let skip_preflight = args
            .get("skip_preflight")
            .or_else(|| args.get("force"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_pdf = asset_path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if is_pdf && !skip_preflight {
            let wide = args.get("wide").and_then(Value::as_bool).unwrap_or(true);
            let target_w_cm = args
                .get("printed_width_cm")
                .and_then(Value::as_f64)
                .unwrap_or(if wide { 16.0 } else { 8.2 });
            if let Some(bbox_xml) = run_pdftotext_bbox(&asset_path) {
                let vga = document_engine::audit_pdf_visual_geometry(
                    &bbox_xml,
                    document_engine::PdfVisualMode::StandaloneFigure {
                        target_width_cm: target_w_cm,
                    },
                );
                let gga = run_mutool_graphic_audit(&asset_path, &bbox_xml);
                let text_overlaps = vga["total_text_overlaps"].as_u64().unwrap_or(0);
                let graphic_overlaps = gga["total_graphic_overlaps"].as_u64().unwrap_or(0);
                let (embedded_raster_count, _, raster_area_fraction) = inspect_pdf_raster_coverage(
                    &asset_path,
                    vga["page_width_pt"].as_f64(),
                    vga["page_height_pt"].as_f64(),
                );
                if text_overlaps > 0 || graphic_overlaps > 0 {
                    let actionable_fixes = build_figure_geometry_hints(
                        text_overlaps,
                        graphic_overlaps,
                        embedded_raster_count,
                        cat,
                    );
                    let out = json!({
                        "ok": false,
                        "action": "visual_audit",
                        "preflight_blocked": true,
                        "asset_path": rel_display(workspace, &asset_path),
                        "category": cat,
                        "text_overlaps": text_overlaps,
                        "graphic_overlaps": graphic_overlaps,
                        "embedded_raster_count": embedded_raster_count,
                        "raster_area_fraction": raster_area_fraction,
                        "visual_geometry_audit": vga,
                        "graphic_geometry_audit": gga,
                        "actionable_fixes": actionable_fixes,
                        "reason": "Preflight deterministic geometry check detected overlapping text or graphics; fix layout overlaps before invoking multi-model vision judges (pass skip_preflight=true to force vision audit)."
                    });
                    return Ok((out.to_string(), None));
                }
            }
        }
        let panel_ctx = ctx.panel_ctx.ok_or_else(|| {
            "paper_figure(action='visual_audit') requires live model-routing context".to_string()
        })?;
        let receipt_root = figure_receipt_root_for(workspace, &asset_path);
        let ov = super::paper_figure_workshop::parse_exemplar_override(args);
        let pack = figure_exemplars::resolve_exemplar_pack(Some(&ov));
        let fetch_online = args
            .get("fetch_exemplars")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let exemplar_refs = super::paper_figure_workshop::ensure_exemplar_reference_images(
            workspace,
            panel_ctx.data_root,
            &pack,
            cat,
            &ov.custom_reference_images,
            fetch_online,
            2,
        );
        let mut caption = args
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut excerpt = args
            .get("manuscript_context")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if caption.trim().is_empty() || excerpt.trim().is_empty() {
            let main_tex = receipt_root.join("main.tex");
            if main_tex.is_file() {
                let expanded = assemble_expanded_tex(&receipt_root, &main_tex);
                if caption.trim().is_empty() {
                    if let Some(fname) = asset_path.file_name().and_then(|n| n.to_str()) {
                        let stem = asset_path
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .unwrap_or(fname);
                        if let Some(pos) = expanded.find(fname).or_else(|| expanded.find(stem)) {
                            let tail = &expanded[pos..];
                            if let Some(cap_idx) = tail.find("\\caption{") {
                                let after = &tail[cap_idx + "\\caption{".len()..];
                                let mut depth = 1usize;
                                let mut end = 0usize;
                                for (i, ch) in after.char_indices() {
                                    match ch {
                                        '{' => depth += 1,
                                        '}' => {
                                            depth -= 1;
                                            if depth == 0 {
                                                end = i;
                                                break;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if end > 0 {
                                    caption = after[..end].trim().to_string();
                                }
                            }
                        }
                    }
                }
                if excerpt.trim().is_empty() {
                    let head: String = expanded.chars().take(28_000).collect();
                    let head_byte_end = head.len();
                    let mut combined = head;
                    // Append tabular blocks from the remainder (e.g. `\input{appendix}` tables)
                    // so vision judges can verify appendix-referenced figure values directly.
                    if head_byte_end < expanded.len() {
                        let tail = &expanded[head_byte_end..];
                        let mut cursor = 0usize;
                        let mut extra_budget = 28_000usize;
                        while extra_budget > 200 {
                            let Some(rel_start) = tail[cursor..].find("\\begin{table") else {
                                break;
                            };
                            let start = cursor + rel_start;
                            let end = tail[start..]
                                .find("\\end{table*}")
                                .map(|i| start + i + "\\end{table*}".len())
                                .or_else(|| {
                                    tail[start..]
                                        .find("\\end{table}")
                                        .map(|i| start + i + "\\end{table}".len())
                                })
                                .unwrap_or(tail.len());
                            let tbl = &tail[start..end];
                            let tbl_chars = tbl.chars().count();
                            if tbl_chars <= extra_budget {
                                combined.push_str("\n\n% [Appendix table excerpt]\n");
                                combined.push_str(tbl);
                                extra_budget = extra_budget.saturating_sub(tbl_chars);
                            }
                            cursor = end;
                            if cursor >= tail.len() {
                                break;
                            }
                        }
                    }
                    excerpt = combined;
                }
            }
        }
        let requested_models = super::paper_panel::parse_requested_models_with_single(args);
        let excluded_models = super::paper_panel::parse_excluded_model_set(args);
        let jury_size = args
            .get("jury_size")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .clamp(1, 3) as usize;
        let require_multi = args
            .get("require_multi_family")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pptx_cand = asset_path.with_extension("pptx");
        let pptx_rel = pptx_cand
            .is_file()
            .then(|| rel_display(&receipt_root, &pptx_cand));
        let (consensus, entry) =
            super::paper_figure_workshop::run_dual_channel_visual_audit_for_figure(
                panel_ctx,
                &receipt_root,
                &asset_path,
                args.get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                cat,
                &caption,
                &excerpt,
                &pack,
                &exemplar_refs,
                &requested_models,
                &excluded_models,
                jury_size,
                require_multi,
                pptx_rel,
            )?;
        let out = json!({
            "ok": consensus.passed,
            "action": "visual_audit",
            "asset_path": rel_display(workspace, &asset_path),
            "exemplar_pack": pack.id,
            "consensus": consensus,
            "receipt": entry,
        });
        return Ok((out.to_string(), None));
    }

    // Mode 0g: Standalone Visual Asset Scout (Iconify/Openverse/workspace + optional T2I plate)
    if action == "find_assets" || action == "scout_assets" || action == "visual_assets" {
        let raw_out = args
            .get("out_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let fig_stem = raw_out
            .and_then(|p| Path::new(p).file_stem().and_then(|s| s.to_str()))
            .or_else(|| {
                args.get("fig_stem")
                    .or_else(|| args.get("figure_id"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("figure_assets")
            .to_string();
        let brief = args
            .get("brief")
            .or_else(|| args.get("query"))
            .or_else(|| args.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("scientific figure visual assets");
        let category = figure_exemplars::normalize_figure_category(
            args.get("category")
                .or_else(|| args.get("role"))
                .and_then(Value::as_str),
        );
        let manuscript = args
            .get("manuscript_context")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(brief);
        let offline = args
            .get("offline_assets")
            .or_else(|| args.get("offline"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || args
                .get("online")
                .and_then(Value::as_bool)
                .is_some_and(|v| !v);
        let enable_t2i = args
            .get("t2i_assets")
            .or_else(|| args.get("t2i"))
            .or_else(|| args.get("include_t2i"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let scout_request = super::paper_figure_assets::FigureAssetScoutRequest {
            workspace,
            fig_stem: &fig_stem,
            brief,
            category,
            manuscript_excerpt: manuscript,
            args,
            palette,
            enable_online: !offline,
            enable_t2i,
        };
        let outcome = super::paper_figure_assets::acquire_figure_visual_assets(&scout_request, ctx);
        let manifest_path_rel = rel_display(workspace, &outcome.manifest_path);
        let contact_sheet_png = outcome.contact_sheet_png;
        let contact_sheet_rel = contact_sheet_png
            .as_ref()
            .map(|p| rel_display(workspace, p));
        let staged = contact_sheet_png.as_ref().and_then(|p| {
            load_sheet_as_verified_image(p).map(|img| {
                (
                    format!("visual asset contact sheet ({})", rel_display(workspace, p)),
                    img,
                )
            })
        });
        let manifest = outcome.manifest;
        let out = json!({
            "ok": true,
            "action": "find_assets",
            "manifest_path": manifest_path_rel,
            "contact_sheet_png": contact_sheet_rel,
            "attached_contact_sheet_for_vision": staged.is_some(),
            "asset_count": manifest.assets.len(),
            "iconify_count": outcome.iconify_count,
            "openverse_count": outcome.openverse_count,
            "t2i_count": outcome.t2i_count,
            "queries": manifest.queries,
            "notes": manifest.notes,
            "assets": manifest.assets,
            "catalog": outcome.catalog,
            "usage_hint": "Embed an asset with <img src=\"{{ASSET:<path>}}\"> using the exact manifest path, or pass asset_files / asset_queries to paper_figure(action='render_html'|'workshop'); workshop auto-scouts assets by default."
        });
        return Ok((out.to_string(), staged));
    }

    // Mode 0f: Full Autonomous 4-Stage Figure Workshop (Zero Human Intervention)
    if action == "workshop" || action == "auto_workshop" || action == "autonomous_workshop" {
        return super::paper_figure_workshop::run_autonomous_figure_workshop(ctx, args, palette);
    }

    // Mode A: Organic T2I zero-text scientific illustration plate generator
    if action == "generate_illustration" || action == "t2i_asset" {
        let raw_out = args
            .get("out_path")
            .or_else(|| args.get("output_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "paper_figure(action='generate_illustration') requires 'out_path' (e.g. 'paper/figures/assets/hero_plate.png')"
                    .to_string()
            })?;
        let out_path = resolve_confined_path(workspace, raw_out)?;
        let subject = args
            .get("subject")
            .or_else(|| args.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "paper_figure(action='generate_illustration') requires 'subject' (or 'prompt')"
                    .to_string()
            })?;
        let metaphor = args
            .get("visual_metaphor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(subject);
        let style_preset = args.get("style_preset").and_then(Value::as_str);
        let curated_prompt =
            figures::build_t2i_illustration_prompt(subject, metaphor, palette, style_preset);

        let mut gen_args = args.as_object().cloned().unwrap_or_default();
        gen_args.insert("prompt".into(), json!(curated_prompt));
        gen_args.insert("output_path".into(), json!(raw_out));
        if !gen_args.contains_key("aspect_ratio") && !gen_args.contains_key("size") {
            gen_args.insert("aspect_ratio".into(), json!("4:3"));
        }
        gen_args.insert("attach_result".into(), json!(false));

        let (gen_json_str, _) = run_paid_media_generation_with_context(
            workspace,
            ctx.owner_user_id,
            ctx.session_role,
            ctx.fallback_approval_roots,
            "generate_image",
            &Value::Object(gen_args),
            ctx.media_provider,
        )?;
        let transparent_bg = args
            .get("transparent_bg")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let padding_px = args
            .get("trim_padding_px")
            .and_then(Value::as_u64)
            .unwrap_or(10) as u32;
        let prep_metrics = if out_path.is_file() {
            tofu_media_studio::motion::cinema::image_ops::prepare_paper_illustration_png(
                &out_path,
                &out_path,
                padding_px,
                transparent_bg,
            )
            .unwrap_or_else(|e| json!({"warning": format!("post-process skipped: {e}")}))
        } else {
            Value::Null
        };
        let attach_preview = args
            .get("attach_preview")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let staged = if attach_preview && out_path.is_file() {
            load_sheet_as_verified_image(&out_path).map(|img| {
                (
                    format!(
                        "paper_figure T2I illustration plate ({})",
                        rel_display(workspace, &out_path)
                    ),
                    img,
                )
            })
        } else {
            None
        };
        let gen_parsed =
            serde_json::from_str::<Value>(&gen_json_str).unwrap_or(json!(gen_json_str));
        let out = json!({
            "ok": out_path.is_file(),
            "action": "generate_illustration",
            "asset_path": rel_display(workspace, &out_path),
            "asset_sha256": sha256_file_hex(&out_path),
            "palette": format!("{palette:?}"),
            "curated_zero_text_prompt": curated_prompt,
            "post_process": prep_metrics,
            "generation_receipt": gen_parsed,
            "attached_preview_for_vision": staged.is_some(),
            "next_step_hint": "Visually inspect the generated plate to verify ZERO garbled text/letters/numbers and crisp visual storytelling, then composite it with pure-vector typography via `paper_figure` (`illustrated_hero`, `illustrated_contrast`, `annotated_graphic`, or `action='render_svg'`)."
        });
        return Ok((out.to_string(), staged));
    }

    // Mode B: Unified 4-Category Publication Blueprint Composer (`compose_figure`),
    // Flat-Icon Diagram Composer (`compose_diagram`), and Custom HTML/SVG -> single-page
    // embedded-font vector PDF (`render_html` / `render_svg`) with real Computer Modern `{{MATH:...}}`.
    if action == "compose_figure"
        || action == "compose_blueprint"
        || action == "compose_chart"
        || action == "render_svg"
        || action == "render_html"
        || action == "compose_diagram"
    {
        let raw_out = args
            .get("out_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("paper_figure(action='{action}') requires 'out_path' ending in '.pdf'")
            })?;
        let out_path = resolve_confined_path(workspace, raw_out)?;
        let mut blueprint_role_hint: Option<FigureRole> = None;
        let (mut source, default_w_mm, default_h_mm, is_html_mode) = if action == "compose_figure"
            || action == "compose_blueprint"
            || action == "compose_chart"
        {
            let spec_val = args.get("spec").filter(|v| v.is_object()).unwrap_or(args);
            let spec: figure_blueprints::FigureBlueprintSpec =
                serde_json::from_value(spec_val.clone()).map_err(|e| {
                    format!("paper_figure(action='{action}') invalid FigureBlueprintSpec: {e}")
                })?;
            blueprint_role_hint = spec.panels.first().map(|p| match &p.content {
                figure_blueprints::PanelContent::WorkedContrast { .. }
                | figure_blueprints::PanelContent::ShiftScatter { .. } => FigureRole::ConceptHero,
                figure_blueprints::PanelContent::TokenMaskGrid { .. }
                | figure_blueprints::PanelContent::EquationContrast { .. }
                | figure_blueprints::PanelContent::PhaseCurve { .. }
                | figure_blueprints::PanelContent::ArchitectureSchematic { .. } => {
                    FigureRole::MethodDiagram
                }
                figure_blueprints::PanelContent::LineChart { .. }
                | figure_blueprints::PanelContent::BarChart { .. }
                | figure_blueprints::PanelContent::ParetoChart { .. }
                | figure_blueprints::PanelContent::HeatmapChart { .. } => FigureRole::ResultChart,
            });
            let html = figure_blueprints::compile_figure_blueprint_html(&spec)?;
            (html, spec.width_mm, spec.height_mm, true)
        } else if action == "compose_diagram" {
            let spec_val = args.get("spec").filter(|v| v.is_object()).unwrap_or(args);
            let spec: figure_studio::DiagramSpec = serde_json::from_value(spec_val.clone())
                .map_err(|e| {
                    format!("paper_figure(action='compose_diagram') invalid DiagramSpec: {e}")
                })?;
            let html = figure_studio::compile_diagram_html(&spec)?;
            (html, spec.width_mm, spec.height_mm, true)
        } else {
            let raw_source = if let Some(inline) = args
                .get("source")
                .or_else(|| args.get("svg"))
                .or_else(|| args.get("html"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                inline.to_string()
            } else if let Some(src_path) = args
                .get("source_path")
                .or_else(|| args.get("html_path"))
                .or_else(|| args.get("svg_path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let resolved = resolve_confined_path(workspace, src_path)?;
                std::fs::read_to_string(&resolved).map_err(|e| {
                    format!("paper_figure(action='{action}') failed reading '{src_path}': {e}")
                })?
            } else {
                return Err(
                    "paper_figure(action='render_svg'|'render_html') requires 'source' (SVG or HTML string) or 'source_path'/'html_path'/'svg_path'"
                        .to_string(),
                );
            };
            let wide = args.get("wide").and_then(Value::as_bool).unwrap_or(true);
            (
                raw_source,
                if wide { 160.0 } else { 77.0 },
                if wide { 88.0 } else { 62.0 },
                action == "render_html",
            )
        };
        // Route legacy asset_paths aliases through the same confined, MIME-aware
        // expansion as explicit ASSET macros, retaining origin until after classification.
        if let Some(assets) = args.get("asset_paths").and_then(Value::as_object) {
            for (placeholder, path) in assets {
                let rel = path.as_str().ok_or("asset_paths values must be strings")?;
                if placeholder.is_empty() || rel.contains(['{', '}']) {
                    return Err("invalid asset_paths alias or path".into());
                }
                let token = tofu_research::research::figure_assets::asset_placeholder_for_path(rel);
                source = source.replace(placeholder, &token);
            }
        }
        let uses_generated_t2i_asset =
            super::paper_figure_assets::source_references_generated_t2i(&source);
        let (with_assets, embedded_asset_count) =
            expand_workspace_asset_placeholders(workspace, &source)?;
        source = with_assets;
        // Expand BOTH real Computer Modern LaTeX math `{{MATH:<latex>[|<pt>][|<hex>]}}`
        // (via single-pass latex + dvisvgm) AND flat-icon macros `{{ICON:name[:tone][:size_px]}}`.
        source = figure_studio::expand_all_figure_macros(&source);
        let width_mm = args
            .get("width_mm")
            .and_then(Value::as_f64)
            .unwrap_or(default_w_mm);
        let height_mm = args
            .get("height_mm")
            .and_then(Value::as_f64)
            .unwrap_or(default_h_mm);
        let needs_chromium_svg = !is_html_mode
            && (source.contains("<image")
                || source.contains("data:image/")
                || source.contains("<foreignObject")
                || source.contains("<style"));
        let figure_input = if is_html_mode {
            FigureInput::Html {
                content: source.clone(),
            }
        } else if needs_chromium_svg {
            // MuPDF's `mutool convert` drops SVG 2 `<image href="data:image/...">` and
            // embedded CSS/foreignObject; wrap in a full-bleed HTML viewport so
            // `figure_render` routes through Chromium headless shell with full SVG 2
            // + embedded-font vector PDF output.
            FigureInput::Html {
                content: format!(
                    "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>html,body{{margin:0;padding:0;width:100%;height:100%;background:#FFFFFF;overflow:hidden;}}svg{{width:100%;height:100%;display:block;}}</style></head><body>{source}</body></html>"
                ),
            }
        } else {
            FigureInput::Svg {
                content: source.clone(),
            }
        };
        let req = FigureRenderRequest {
            input: figure_input,
            output_path: out_path.to_string_lossy().into_owned(),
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
            font_family: Some(
                args.get("font_family")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Inter")
                    .to_string(),
            ),
            base_font_size_pt: args.get("base_font_size_pt").and_then(Value::as_f64),
            min_font_pt: args.get("min_font_pt").and_then(Value::as_f64),
            renderer_path: None,
        };
        let receipt = figure_render::render_figure(&req).map_err(|e| e.to_string())?;
        let target_w_cm = width_mm / 10.0;
        let bbox_xml = run_pdftotext_bbox(&out_path);
        let (visual_geometry_audit, graphic_audit) = match bbox_xml.as_deref() {
            Some(xml) => (
                document_engine::audit_pdf_visual_geometry(
                    xml,
                    document_engine::PdfVisualMode::StandaloneFigure {
                        target_width_cm: target_w_cm,
                    },
                ),
                Some(run_mutool_graphic_audit(&out_path, xml)),
            ),
            None => (
                document_engine::unverified_visual_geometry_audit(
                    "pdftotext -bbox-layout produced no text geometry",
                ),
                Some(document_engine::unverified_graphic_geometry_audit(
                    "pdftotext -bbox-layout produced no text geometry",
                )),
            ),
        };
        let stem = out_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("fig");
        let preview_stem = out_path.with_file_name(format!("{stem}_preview"));
        let mut pixel_audit = Value::Null;
        let mut preview_rel = None;
        let mut staged = None;
        let attach_preview = args
            .get("attach_preview")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let Some(png_path) = render_single_pdf_png(&out_path, &preview_stem, 200) {
            if let Some(pa) = audit_figure_preview_png(&png_path, 200) {
                pixel_audit = pa;
            }
            let rel = rel_display(workspace, &png_path);
            if attach_preview {
                if let Some(img) = load_sheet_as_verified_image(&png_path) {
                    staged = Some((format!("paper_figure {action} preview ({rel})"), img));
                }
            }
            preview_rel = Some(rel);
        }
        let role = args
            .get("role")
            .and_then(Value::as_str)
            .and_then(figures::figure_role_for_kind)
            .or(blueprint_role_hint)
            .unwrap_or(if action == "compose_diagram" {
                FigureRole::ConceptHero
            } else {
                FigureRole::MethodDiagram
            });
        let (embedded_raster_count, _max_raster_px, raster_area_fraction) =
            inspect_pdf_raster_coverage(
                &out_path,
                visual_geometry_audit["page_width_pt"].as_f64(),
                visual_geometry_audit["page_height_pt"].as_f64(),
            );
        let explicit_t2i = args
            .get("t2i_assisted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Picture format and PDF coverage do not establish how an image was made.
        let has_t2i = explicit_t2i || uses_generated_t2i_asset;
        let audit_entry = record_figure_audit_receipt(
            workspace,
            &out_path,
            args.get("label")
                .and_then(Value::as_str)
                .map(str::to_string),
            role,
            target_w_cm,
            palette,
            bbox_xml.as_deref(),
            &visual_geometry_audit,
            graphic_audit.as_ref(),
            &pixel_audit,
            args.get("panel_width_fraction")
                .and_then(Value::as_f64)
                .unwrap_or(if role == FigureRole::ConceptHero {
                    1.0
                } else {
                    0.95
                }),
            args.get("panel_gutter_cm")
                .and_then(Value::as_f64)
                .unwrap_or(0.32),
            PanelAlignment::Center,
            has_t2i,
            if role == FigureRole::ConceptHero {
                Some(4)
            } else if role == FigureRole::MethodDiagram {
                Some(3)
            } else {
                None
            },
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
        let style_audit = audit_entry.as_ref().map(|e| {
            let name = e
                .figure_label
                .clone()
                .unwrap_or_else(|| e.asset_rel_path.clone());
            figure_depth_audit::audit_figures_with_style(&[(name, e.to_audit_input())])
        });
        let geom_ok = visual_geometry_audit.is_null() || visual_geometry_audit["passed"] != false;
        let graphic_ok = graphic_audit.as_ref().is_none_or(|g| g["passed"] != false);
        let clip_ok = pixel_audit.is_null() || pixel_audit["edge_clipped"] != true;
        let dom_ok = receipt
            .dom_layout_audit
            .as_ref()
            .is_none_or(|d| !d.active || d.passed);
        let mut pptx_rel = None;
        let mut pptd_rel = None;
        let mut pptx_export = Value::Null;
        if args
            .get("export_pptx")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let pptx_p = out_path.with_extension("pptx");
            let pptd_p = out_path.with_extension("pptd.json");
            let font_fam = args
                .get("font_family")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Inter");
            let pptx_scale = args
                .get("pptx_scale")
                .and_then(Value::as_f64)
                .unwrap_or(1.0);
            match super::paper_figure_workshop::export_source_to_editable_pptx(
                workspace,
                &source,
                is_html_mode,
                width_mm,
                height_mm,
                palette,
                font_fam,
                &pptx_p,
                Some(&pptd_p),
                pptx_scale,
                args.get("label").and_then(Value::as_str),
            ) {
                Ok(rec) => {
                    pptx_rel = Some(rel_display(workspace, &pptx_p));
                    pptd_rel = Some(rel_display(workspace, &pptd_p));
                    pptx_export = rec;
                }
                Err(e) => {
                    pptx_export = json!({ "ok": false, "warning": e });
                }
            }
        }
        let out = json!({
            "ok": geom_ok && graphic_ok && clip_ok && dom_ok,
            "action": action,
            "pdf_path": rel_display(workspace, &out_path),
            "pptx_path": pptx_rel,
            "pptd_path": pptd_rel,
            "pptx_export": pptx_export,
            "embedded_asset_count": embedded_asset_count,
            "embedded_raster_count": embedded_raster_count,
            "raster_area_fraction": raster_area_fraction,
            "dom_layout_audit": receipt.dom_layout_audit,
            "render_receipt": receipt,
            "preview_png": preview_rel,
            "attached_preview_for_vision": staged.is_some(),
            "visual_geometry_audit": visual_geometry_audit,
            "graphic_geometry_audit": graphic_audit,
            "pixel_audit": pixel_audit,
            "figure_style_audit": style_audit,
            "figure_audit_receipt": audit_entry,
        });
        return Ok((out.to_string(), staged));
    }

    // Mode C: Inspect ANY existing workspace figure (.pdf / .tex / .png) and emit a verified SHA-256 audit receipt!
    if action == "inspect" {
        let raw_in = extract_figure_input_path(args).ok_or_else(|| {
            "paper_figure(action='inspect') requires 'path' (or 'file_path' / 'figure_path') pointing to an existing .pdf, .tex, or .png figure"
                .to_string()
        })?;
        let asset_path = resolve_confined_path(workspace, raw_in)?;
        if !asset_path.is_file() {
            return Err(format!("figure asset not found: {raw_in}"));
        }
        let wide = args.get("wide").and_then(Value::as_bool).unwrap_or(true);
        let target_w_cm = args
            .get("printed_width_cm")
            .and_then(Value::as_f64)
            .unwrap_or(if wide { 16.0 } else { 8.2 });
        let ext = asset_path
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut pdf_to_inspect = (ext == "pdf").then(|| asset_path.clone());
        let mut _tmp_guard: Option<tempfile::TempDir> = None;
        if ext == "tex" {
            let tex_body = std::fs::read_to_string(&asset_path)
                .map_err(|e| format!("failed to read {}: {e}", asset_path.display()))?;
            let stem = asset_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("fig");
            let tmp_dir = tempfile::Builder::new()
                .prefix("tofu-paper-inspect-")
                .tempdir()
                .map_err(|e| format!("failed to create inspect tempdir: {e}"))?;
            if let Some(parent) = asset_path.parent() {
                stage_referenced_figure_assets(workspace, parent, tmp_dir.path(), &tex_body);
            }
            let standalone = figures::wrap_standalone_tex_at_width(&tex_body, palette, target_w_cm);
            let tex_name = format!("{stem}.tex");
            std::fs::write(tmp_dir.path().join(&tex_name), standalone)
                .map_err(|e| format!("failed to write standalone tex: {e}"))?;
            let (ok, log) = run_pdflatex_cmd(tmp_dir.path(), &tex_name, "pdflatex", 2);
            if !ok {
                return Err(format!(
                    "standalone compile failed while inspecting {raw_in}: {}",
                    log.lines()
                        .filter(|l| l.starts_with('!') || l.contains("Error"))
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                ));
            }
            pdf_to_inspect = Some(tmp_dir.path().join(format!("{stem}.pdf")));
            _tmp_guard = Some(tmp_dir);
        }

        let mut bbox_xml = None;
        let mut visual_geometry_audit = Value::Null;
        let mut graphic_audit: Option<Value> = None;
        let mut pixel_audit = Value::Null;
        let mut preview_rel = None;
        let mut staged = None;
        let attach_preview = args
            .get("attach_preview")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if let Some(ref pdf) = pdf_to_inspect {
            bbox_xml = run_pdftotext_bbox(pdf);
            match bbox_xml.as_deref() {
                Some(xml) => {
                    visual_geometry_audit = document_engine::audit_pdf_visual_geometry(
                        xml,
                        document_engine::PdfVisualMode::StandaloneFigure {
                            target_width_cm: target_w_cm,
                        },
                    );
                    graphic_audit = Some(run_mutool_graphic_audit(pdf, xml));
                }
                None => {
                    let reason = "pdftotext -bbox-layout produced no text geometry";
                    visual_geometry_audit =
                        document_engine::unverified_visual_geometry_audit(reason);
                    graphic_audit =
                        Some(document_engine::unverified_graphic_geometry_audit(reason));
                }
            }
            let stem = asset_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("fig");
            let preview_stem = asset_path.with_file_name(format!("{stem}_inspect_preview"));
            if let Some(png_path) = render_single_pdf_png(pdf, &preview_stem, 200) {
                if let Some(pa) = audit_figure_preview_png(&png_path, 200) {
                    pixel_audit = pa;
                }
                let rel = rel_display(workspace, &png_path);
                if attach_preview {
                    if let Some(img) = load_sheet_as_verified_image(&png_path) {
                        staged = Some((format!("paper_figure inspect ({rel})"), img));
                    }
                }
                preview_rel = Some(rel);
            }
        } else if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
            if let Some(pa) = audit_figure_preview_png(&asset_path, 200) {
                pixel_audit = pa;
            }
            let rel = rel_display(workspace, &asset_path);
            if attach_preview {
                if let Some(img) = load_sheet_as_verified_image(&asset_path) {
                    staged = Some((format!("paper_figure inspect ({rel})"), img));
                }
            }
            preview_rel = Some(rel);
        }

        let role = args
            .get("role")
            .and_then(Value::as_str)
            .and_then(figures::figure_role_for_kind)
            .unwrap_or(FigureRole::ResultChart);
        let (embedded_raster_count, max_raster_px, raster_area_fraction) = pdf_to_inspect
            .as_deref()
            .map(|pdf| {
                inspect_pdf_raster_coverage(
                    pdf,
                    visual_geometry_audit["page_width_pt"].as_f64(),
                    visual_geometry_audit["page_height_pt"].as_f64(),
                )
            })
            .unwrap_or((0, 0, 0.0));
        let receipt_root = figure_receipt_root_for(workspace, &asset_path);
        let rel_asset = rel_display(&receipt_root, &asset_path);
        let existing_receipt = {
            let store = figure_audit_receipt::load_receipt_store(&receipt_root);
            figure_audit_receipt::verified_receipt_for_asset_unbound(
                &store,
                &receipt_root,
                &rel_asset,
            )
        };
        let explicit_t2i = args.get("t2i_assisted").and_then(Value::as_bool);
        let receipt_marks_curated_asset =
            existing_receipt.as_ref().is_some_and(|e| !e.t2i_assisted);
        let detected_raster_clipart = explicit_t2i.is_none()
            && !receipt_marks_curated_asset
            && matches!(role, FigureRole::ConceptHero | FigureRole::MethodDiagram)
            && embedded_raster_count > 0
            && (raster_area_fraction >= 0.12 || max_raster_px >= 40_000);
        let effective_t2i = explicit_t2i.unwrap_or(false)
            || existing_receipt.as_ref().is_some_and(|e| e.t2i_assisted);
        let receipt_entry = record_figure_audit_receipt(
            workspace,
            &asset_path,
            args.get("label")
                .and_then(Value::as_str)
                .map(str::to_string),
            role,
            target_w_cm,
            palette,
            bbox_xml.as_deref(),
            &visual_geometry_audit,
            graphic_audit.as_ref(),
            &pixel_audit,
            args.get("panel_width_fraction")
                .and_then(Value::as_f64)
                .unwrap_or(if role == FigureRole::ConceptHero {
                    1.0
                } else {
                    0.92
                }),
            args.get("panel_gutter_cm")
                .and_then(Value::as_f64)
                .unwrap_or(0.35),
            PanelAlignment::Center,
            effective_t2i,
            if role == FigureRole::ConceptHero {
                Some(4)
            } else if role == FigureRole::MethodDiagram {
                Some(3)
            } else {
                None
            },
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
        let style_audit = receipt_entry.as_ref().map(|e| {
            let name = e
                .figure_label
                .clone()
                .unwrap_or_else(|| e.asset_rel_path.clone());
            figure_depth_audit::audit_figures_with_style(&[(name, e.to_audit_input())])
        });
        let geom_ok = visual_geometry_audit.is_null() || visual_geometry_audit["passed"] != false;
        let graphic_ok = graphic_audit.as_ref().is_none_or(|g| g["passed"] != false);
        let clip_ok = pixel_audit.is_null() || pixel_audit["edge_clipped"] != true;
        let style_ok = style_audit.as_ref().is_none_or(|s| s.passed);
        let role_tag = match role {
            FigureRole::ConceptHero => "concept_hero",
            FigureRole::MethodDiagram => "method_diagram",
            FigureRole::ResultChart => "result_chart",
            FigureRole::Other => "other",
        };
        let actionable_hints = build_figure_geometry_hints(
            visual_geometry_audit["total_text_overlaps"]
                .as_u64()
                .unwrap_or(0),
            graphic_audit
                .as_ref()
                .and_then(|g| g["total_graphic_overlaps"].as_u64())
                .unwrap_or(0),
            embedded_raster_count,
            role_tag,
        );
        let out = json!({
            "ok": geom_ok && graphic_ok && clip_ok && style_ok,
            "action": "inspect",
            "asset_path": rel_display(workspace, &asset_path),
            "preview_png": preview_rel,
            "attached_preview_for_vision": staged.is_some(),
            "embedded_raster_count": embedded_raster_count,
            "raster_area_fraction": raster_area_fraction,
            "detected_raster_clipart": detected_raster_clipart,
            "visual_geometry_audit": visual_geometry_audit,
            "graphic_geometry_audit": graphic_audit,
            "pixel_audit": pixel_audit,
            "figure_audit_receipt": receipt_entry,
            "style_audit": style_audit,
            "actionable_hints": actionable_hints,
        });
        return Ok((out.to_string(), staged));
    }

    // Mode D (default): Typed pure-vector or T2I-hybrid TikZ/pgfplots spec or CSV
    let raw_out = args
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_figure requires 'out_path' (e.g. 'paper/figures/fig_overview.tex')".to_string()
        })?;
    let out_path = resolve_confined_path(workspace, raw_out)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("failed to create figure dir: {e}"))?;
    }

    let (spec_kind, tex_body) = if let Some(spec) = args.get("spec").filter(|v| v.is_object()) {
        let kind = spec["kind"].as_str().unwrap_or("");
        let tex = if args["label"] == "fig:overview"
            && args["wide"] == false
            && matches!(kind, "paradigm_contrast" | "contrast")
        {
            let contrast = serde_json::from_value(spec.clone())
                .map_err(|err| format!("Invalid opening contrast: {err}"))?;
            figures::render_opening_contrast(&contrast)?
        } else {
            figures::render_figure_spec_json(spec)?
        };
        (kind.to_owned(), tex)
    } else if let Some(csv) = args
        .get("csv_text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let xl = args.get("xlabel").and_then(Value::as_str).unwrap_or("x");
        let yl = args.get("ylabel").and_then(Value::as_str).unwrap_or("y");
        let chart = figures::render_results_csv(csv, xl, yl)
            .map_err(|reason| format!("csv_text: {reason}"))?;
        ("csv_auto".to_string(), chart.tex)
    } else if args.get("kind").and_then(Value::as_str).is_some() {
        (
            args["kind"].as_str().unwrap_or("").to_string(),
            figures::render_figure_spec_json(args)?,
        )
    } else {
        return Err(format!(
            "paper_figure requires either a typed 'spec' object (kind in {:?}), 'csv_text', or action in ['exemplar_recipes','list_icons','compose_figure','compose_diagram','render_svg','render_html','inspect','generate_illustration']",
            figures::FIGURE_KINDS
        ));
    };

    if tex_body.trim().is_empty() {
        return Err(
            "figure renderer produced empty LaTeX (check non-empty series/steps/values)".into(),
        );
    }

    std::fs::write(&out_path, &tex_body)
        .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;

    let fname = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("fig.tex")
        .to_string();
    let figure_audit =
        document_engine::pgfplots_figure_quality_audit(&[(fname.clone(), tex_body.clone())]);

    let default_wide = matches!(
        spec_kind.as_str(),
        "paradigm_contrast"
            | "contrast"
            | "illustrated_hero"
            | "illustrated_contrast"
            | "annotated_graphic"
            | "staged_pipeline"
            | "pipeline"
            | "architecture_flow"
            | "architecture"
            | "multibranch"
            | "multipanel"
            | "groupplot"
            | "qualitative_case"
            | "case_study"
            | "composite"
    );
    let wide = args
        .get("wide")
        .and_then(Value::as_bool)
        .unwrap_or(default_wide);
    let label = args
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let stem = out_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("figure");
            format!("fig:{stem}")
        });
    let caption = args
        .get("caption")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Empirical results.");
    let rel_include = format!("figures/{fname}");
    let include_snippet = figures::wrap_figure_float(
        &rel_include,
        &figures::tex_escape_math_aware(caption),
        &label,
        wide,
    );

    let compile_preview = args
        .get("compile_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let attach_preview = args
        .get("attach_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut compiled_ok = None;
    let mut compile_error = None;
    let mut preview_rel = None;
    let mut staged = None;
    let mut visual_geometry_audit = Value::Null;
    let mut graphic_audit = None;
    let mut pixel_audit = Value::Null;
    let mut recorded_receipt = None;

    if compile_preview {
        let stem = out_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("fig");
        match tempfile::Builder::new().prefix("tofu-paper-fig-").tempdir() {
            Ok(tmp_dir) => {
                let tmp_path = tmp_dir.path();
                if let Some(out_parent) = out_path.parent() {
                    stage_referenced_figure_assets(workspace, out_parent, tmp_path, &tex_body);
                }
                let target_w_cm = if wide { 16.0 } else { 7.7 };
                let standalone =
                    figures::wrap_standalone_tex_at_width(&tex_body, palette, target_w_cm);
                let tex_name = format!("{stem}.tex");
                if let Err(e) = std::fs::write(tmp_path.join(&tex_name), standalone) {
                    compiled_ok = Some(false);
                    compile_error = Some(format!("failed to write preview tex: {e}"));
                } else {
                    let (ok, log) = run_pdflatex_cmd(tmp_path, &tex_name, "pdflatex", 2);
                    compiled_ok = Some(ok);
                    if ok {
                        let pdf = tmp_path.join(format!("{stem}.pdf"));
                        let bbox_xml = run_pdftotext_bbox(&pdf);
                        match bbox_xml.as_deref() {
                            Some(xml) => {
                                visual_geometry_audit = document_engine::audit_pdf_visual_geometry(
                                    xml,
                                    document_engine::PdfVisualMode::StandaloneFigure {
                                        target_width_cm: target_w_cm,
                                    },
                                );
                                graphic_audit = Some(run_mutool_graphic_audit(&pdf, xml));
                            }
                            None => {
                                let reason = "pdftotext -bbox-layout produced no text geometry";
                                visual_geometry_audit =
                                    document_engine::unverified_visual_geometry_audit(reason);
                                graphic_audit = Some(
                                    document_engine::unverified_graphic_geometry_audit(reason),
                                );
                            }
                        }
                        let preview_stem = out_path.with_file_name(format!("{stem}_preview"));
                        if let Some(png_path) = render_single_pdf_png(&pdf, &preview_stem, 200) {
                            if let Some(pa) = audit_figure_preview_png(&png_path, 200) {
                                pixel_audit = pa;
                            }
                            let rel = rel_display(workspace, &png_path);
                            if attach_preview {
                                if let Some(img) = load_sheet_as_verified_image(&png_path) {
                                    staged = Some((format!("paper_figure preview ({rel})"), img));
                                }
                            }
                            preview_rel = Some(rel);
                        }
                        let role =
                            figures::figure_role_for_kind(&spec_kind).unwrap_or(FigureRole::Other);
                        let is_t2i = !figures::extract_includegraphics_paths(&tex_body).is_empty();
                        recorded_receipt = record_figure_audit_receipt(
                            workspace,
                            &out_path,
                            Some(label.clone()),
                            role,
                            target_w_cm,
                            palette,
                            bbox_xml.as_deref(),
                            &visual_geometry_audit,
                            graphic_audit.as_ref(),
                            &pixel_audit,
                            0.94,
                            0.32,
                            PanelAlignment::Center,
                            is_t2i,
                            if role == FigureRole::ConceptHero {
                                Some(4)
                            } else if role == FigureRole::MethodDiagram {
                                Some(3)
                            } else {
                                None
                            },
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
                    } else {
                        let err_lines: Vec<&str> = log
                            .lines()
                            .filter(|l| l.starts_with('!') || l.contains("Error"))
                            .take(6)
                            .collect();
                        compile_error = Some(err_lines.join("\n"));
                    }
                }
            }
            Err(e) => {
                compiled_ok = Some(false);
                compile_error = Some(format!("failed to create preview temp dir: {e}"));
            }
        }
    }

    let geom_ok = visual_geometry_audit.is_null() || visual_geometry_audit["passed"] != false;
    let graphic_ok = graphic_audit.as_ref().is_none_or(|g| g["passed"] != false);
    let clip_ok = pixel_audit.is_null() || pixel_audit["edge_clipped"] != true;
    let ok = compiled_ok.unwrap_or(true)
        && figure_audit["passed"] != false
        && geom_ok
        && graphic_ok
        && clip_ok;
    let out = json!({
        "ok": ok,
        "kind": spec_kind,
        "tex_path": rel_display(workspace, &out_path),
        "label": label,
        "wide": wide,
        "compiled_standalone": compiled_ok,
        "compile_error": compile_error,
        "preview_png": preview_rel,
        "attached_preview_for_vision": staged.is_some(),
        "figure_audit": figure_audit,
        "visual_geometry_audit": visual_geometry_audit,
        "graphic_geometry_audit": graphic_audit,
        "pixel_audit": pixel_audit,
        "figure_audit_receipt": recorded_receipt,
        "include_snippet": include_snippet,
        "next_step_hint": if ok {
            "Visually inspect the attached PNG preview for label clarity and layout balance, then paste `include_snippet` into the target section and reference it via Figure~\\ref{...}."
        } else {
            "Inspect `compile_error` / `figure_audit` / `visual_geometry_audit` / `graphic_geometry_audit` / `pixel_audit` (fix any text/graphic overlaps, sub-tiny fonts, or edge clipping), and re-run `paper_figure`."
        }
    });
    Ok((out.to_string(), staged))
}

// ── 3. `paper_table` ─────────────────────────────────────────────────────

fn run_paper_table(
    workspace: &Path,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let raw_out = args
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_table requires 'out_path' (e.g. 'paper/tables/tab_main.tex')".to_string()
        })?;
    let out_path = resolve_confined_path(workspace, raw_out)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("failed to create table dir: {e}"))?;
    }

    let spec_val = args.get("spec").filter(|v| v.is_object()).unwrap_or(args);
    let spec: figures::TableSpec = serde_json::from_value(spec_val.clone()).map_err(|e| {
        format!(
            "invalid TableSpec JSON: {e}. Expected template: {}",
            figures::TABLE_SPEC_TEMPLATE
        )
    })?;
    let tex = figures::render_booktabs_table_tex(&spec);
    if tex.trim().is_empty() {
        return Err(
            "table renderer produced empty LaTeX (ensure non-empty columns and rows)".into(),
        );
    }
    std::fs::write(&out_path, &tex)
        .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;

    let palette = PalettePreset::from_name(args.get("palette").and_then(Value::as_str));
    let compile_preview = args
        .get("compile_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let attach_preview = args
        .get("attach_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let fname = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tab.tex")
        .to_string();
    let table_audit =
        document_engine::booktabs_table_quality_audit(&[(fname.clone(), tex.clone())]);

    let mut compiled_ok = None;
    let mut preview_rel = None;
    let mut staged = None;
    let mut visual_geometry_audit = Value::Null;
    let mut pixel_audit = Value::Null;

    if compile_preview {
        let stem = out_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("tab");
        match tempfile::Builder::new().prefix("tofu-paper-tab-").tempdir() {
            Ok(tmp_dir) => {
                let tmp_path = tmp_dir.path();
                let inner: String = tex
                    .lines()
                    .filter(|l| {
                        let t = l.trim();
                        !t.starts_with("\\begin{table")
                            && !t.starts_with("\\end{table")
                            && !t.starts_with("\\caption{")
                            && !t.starts_with("\\label{")
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let target_w_cm = if spec.wide { 15.8 } else { 7.7 };
                let standalone = format!(
                    "\\documentclass[border=6pt]{{standalone}}\n\
                     \\usepackage[T1]{{fontenc}}\n\
                     \\usepackage[utf8]{{inputenc}}\n\
                     \\usepackage{{amsmath,amssymb,times}}\n\
                     \\providecommand{{\\citep}}[1]{{[#1]}}\n\
                     {}\
                     \\begin{{document}}\n\
                     \\begin{{minipage}}{{{target_w_cm:.1}cm}}\n\
                     \\centering\n\
                     {{\\small\\textbf{{Table Preview:}} {}}}\\\\[5pt]\n\
                     {inner}\n\
                     \\end{{minipage}}\n\
                     \\end{{document}}\n",
                    figures::figure_preamble_packages(palette),
                    figures::tex_escape_math_aware(spec.caption.trim())
                );
                let tex_name = format!("{stem}.tex");
                if std::fs::write(tmp_path.join(&tex_name), standalone).is_err() {
                    compiled_ok = Some(false);
                } else {
                    let (ok, _) = run_pdflatex_cmd(tmp_path, &tex_name, "pdflatex", 1);
                    compiled_ok = Some(ok);
                    if ok {
                        let pdf = tmp_path.join(format!("{stem}.pdf"));
                        visual_geometry_audit = match run_pdftotext_bbox(&pdf) {
                            Some(xml) => document_engine::audit_pdf_visual_geometry(
                                &xml,
                                document_engine::PdfVisualMode::StandaloneFigure {
                                    target_width_cm: target_w_cm,
                                },
                            ),
                            None => document_engine::unverified_visual_geometry_audit(
                                "pdftotext -bbox-layout produced no text geometry",
                            ),
                        };
                        let preview_stem = out_path.with_file_name(format!("{stem}_preview"));
                        if let Some(png_path) = render_single_pdf_png(&pdf, &preview_stem, 200) {
                            if let Some(pa) = audit_figure_preview_png(&png_path, 200) {
                                pixel_audit = pa;
                            }
                            let rel = rel_display(workspace, &png_path);
                            if attach_preview {
                                if let Some(img) = load_sheet_as_verified_image(&png_path) {
                                    staged = Some((format!("paper_table preview ({rel})"), img));
                                }
                            }
                            preview_rel = Some(rel);
                        }
                    }
                }
            }
            Err(_) => {
                compiled_ok = Some(false);
            }
        }
    }

    let include_snippet = format!("\\input{{tables/{fname}}}");
    let geom_ok = visual_geometry_audit.is_null() || visual_geometry_audit["passed"] != false;

    Ok((
        json!({
            "ok": compiled_ok.unwrap_or(true) && table_audit["passed"] != false && geom_ok,
            "tex_path": rel_display(workspace, &out_path),
            "label": spec.label,
            "compiled_standalone": compiled_ok,
            "preview_png": preview_rel,
            "attached_preview_for_vision": staged.is_some(),
            "table_audit": table_audit,
            "visual_geometry_audit": visual_geometry_audit,
            "pixel_audit": pixel_audit,
            "include_snippet": include_snippet,
            "next_step_hint": "Inspect the attached table PNG preview, paste `include_snippet` at top-level paragraph scope in your experiments section (NEVER wrap it inside another \\begin{table} or \\begin{figure}, as the generated file already contains \\begin{table*}[t]...\\end{table*}), and write an analytical paragraph discussing Table~\\ref{...} (lead with takeaway + causal explanation, never passive cell recitation)."
        })
        .to_string(),
        staged,
    ))
}

// ── 4. `paper_algorithm` ─────────────────────────────────────────────────

fn algorithm_preview_ok(
    compiled_ok: Option<bool>,
    visual_geometry_audit: &Value,
    pixel_audit: &Value,
) -> bool {
    compiled_ok == Some(true)
        && visual_geometry_audit.get("passed").and_then(Value::as_bool) == Some(true)
        && visual_geometry_audit
            .get("unverified")
            .and_then(Value::as_bool)
            != Some(true)
        && pixel_audit.get("edge_clipped").and_then(Value::as_bool) == Some(false)
}

fn run_paper_algorithm(
    workspace: &Path,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let raw_out = args
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "paper_algorithm requires 'out_path' (e.g. 'paper/sections/alg_method.tex')".to_string()
        })?;
    let out_path = resolve_confined_path(workspace, raw_out)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("failed to create dir: {e}"))?;
    }

    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("algorithm")
        .trim()
        .to_lowercase();
    let spec_val = args.get("spec").filter(|v| v.is_object()).unwrap_or(args);
    let palette = PalettePreset::from_name(args.get("palette").and_then(Value::as_str));

    let (tex, label, is_wide) =
        if kind == "takeaway_box" || kind == "callout" || kind == "insight_box" {
            let spec: figures::TakeawayBoxSpec = serde_json::from_value(spec_val.clone())
                .map_err(|e| format!("invalid TakeawayBoxSpec JSON: {e}"))?;
            (
                figures::render_takeaway_box_tex(&spec),
                String::new(),
                false,
            )
        } else {
            let spec: figures::AlgorithmSpec =
                serde_json::from_value(spec_val.clone()).map_err(|e| {
                    format!(
                        "invalid AlgorithmSpec JSON: {e}. Expected template: {}",
                        figures::ALGORITHM_SPEC_TEMPLATE
                    )
                })?;
            let lbl = spec.label.clone();
            let wide = spec.wide;
            (figures::render_algorithm_tex(&spec), lbl, wide)
        };

    std::fs::write(&out_path, &tex)
        .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;

    let compile_preview = args
        .get("compile_preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attach_preview = args
        .get("attach_preview")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut compiled_ok = None;
    let mut preview_rel = None;
    let mut staged = None;
    let mut visual_geometry_audit = Value::Null;
    let mut pixel_audit = Value::Null;

    if compile_preview {
        let stem = out_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("alg");
        match tempfile::Builder::new().prefix("tofu-paper-alg-").tempdir() {
            Ok(tmp_dir) => {
                let tmp_path = tmp_dir.path();
                let target_w_cm = if is_wide { 15.8 } else { 7.7 };
                let body_tex =
                    if kind == "takeaway_box" || kind == "callout" || kind == "insight_box" {
                        tex.clone()
                    } else {
                        tex.replace("\\begin{algorithm*}[t]", "\\begin{algorithm}[H]")
                            .replace("\\begin{algorithm}[t]", "\\begin{algorithm}[H]")
                            .replace("\\end{algorithm*}", "\\end{algorithm}")
                    };
                let standalone = format!(
                    "\\documentclass[border=6pt]{{standalone}}\n\
                     \\usepackage[T1]{{fontenc}}\n\
                     \\usepackage[utf8]{{inputenc}}\n\
                     \\usepackage{{amsmath,amssymb,times,algorithm,algorithmic}}\n\
                     {}\
                     \\begin{{document}}\n\
                     \\begin{{minipage}}{{{target_w_cm:.1}cm}}\n\
                     {body_tex}\n\
                     \\end{{minipage}}\n\
                     \\end{{document}}\n",
                    figures::figure_preamble_packages(palette),
                );
                let tex_name = format!("{stem}.tex");
                if std::fs::write(tmp_path.join(&tex_name), standalone).is_err() {
                    compiled_ok = Some(false);
                } else {
                    let (ok, _) = run_pdflatex_cmd(tmp_path, &tex_name, "pdflatex", 1);
                    compiled_ok = Some(ok);
                    if ok {
                        let pdf = tmp_path.join(format!("{stem}.pdf"));
                        visual_geometry_audit = match run_pdftotext_bbox(&pdf) {
                            Some(xml) => document_engine::audit_pdf_visual_geometry(
                                &xml,
                                document_engine::PdfVisualMode::StandaloneFigure {
                                    target_width_cm: target_w_cm,
                                },
                            ),
                            None => document_engine::unverified_visual_geometry_audit(
                                "pdftotext -bbox-layout produced no text geometry",
                            ),
                        };
                        let preview_stem = out_path.with_file_name(format!("{stem}_preview"));
                        if let Some(png_path) = render_single_pdf_png(&pdf, &preview_stem, 200) {
                            if let Some(pa) = audit_figure_preview_png(&png_path, 200) {
                                pixel_audit = pa;
                            }
                            let rel = rel_display(workspace, &png_path);
                            if attach_preview {
                                if let Some(img) = load_sheet_as_verified_image(&png_path) {
                                    staged =
                                        Some((format!("paper_algorithm preview ({rel})"), img));
                                }
                            }
                            preview_rel = Some(rel);
                        }
                    }
                }
            }
            Err(_) => {
                compiled_ok = Some(false);
            }
        }
    }

    let rel_from_parent = out_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|d| d.to_str())
        .zip(out_path.file_name().and_then(|n| n.to_str()))
        .map(|(dir, file)| format!("{dir}/{file}"))
        .unwrap_or_else(|| rel_display(workspace, &out_path));

    let ok = algorithm_preview_ok(compiled_ok, &visual_geometry_audit, &pixel_audit);
    Ok((
        json!({
            "ok": ok,
            "kind": kind,
            "tex_path": rel_display(workspace, &out_path),
            "label": label,
            "compiled_standalone": compiled_ok,
            "preview_png": preview_rel,
            "attached_preview_for_vision": staged.is_some(),
            "visual_geometry_audit": visual_geometry_audit,
            "pixel_audit": pixel_audit,
            "include_snippet": format!("\\input{{{rel_from_parent}}}"),
            "next_step_hint": "Include via `include_snippet` inside your section and reference Algorithm~\\ref{...} in prose."
        })
        .to_string(),
        staged,
    ))
}

// ── 5. `paper_compile` ───────────────────────────────────────────────────

fn copy_project_for_build(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "build destination must be a non-symlink directory",
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(dst)?;
        }
        Err(err) => return Err(err),
    }
    copy_project_dir_entries(src, dst)
}

fn copy_project_dir_entries(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Skip rendered previews/PDFs and stale aux build artifacts when staging clean build.
        if matches!(name_str.as_ref(), "previews" | ".git" | "target") {
            continue;
        }
        let path = entry.path();
        let target = dst.join(&name);
        if file_type.is_dir() {
            std::fs::create_dir(&target)?;
            copy_project_dir_entries(&path, &target)?;
        } else if file_type.is_file() {
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("aux" | "bbl" | "blg" | "log" | "out" | "fls" | "fdb_latexmk" | "synctex")
            ) {
                continue;
            }
            let mut src_opts = std::fs::OpenOptions::new();
            src_opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                src_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut src_file = match src_opts.open(&path) {
                Ok(file) => file,
                #[cfg(unix)]
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => continue,
                Err(err) => return Err(err),
            };
            if !src_file.metadata()?.file_type().is_file() {
                continue;
            }
            let mut dst_opts = std::fs::OpenOptions::new();
            dst_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                dst_opts.custom_flags(libc::O_NOFOLLOW);
            }
            let mut dst_file = dst_opts.open(&target)?;
            std::io::copy(&mut src_file, &mut dst_file)?;
        }
    }
    Ok(())
}

fn validate_safe_tex_rel_path<'a>(raw: &'a str, label: &str) -> Result<Vec<&'a OsStr>, String> {
    if raw.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if raw.bytes().any(|b| b == 0) {
        return Err(format!("{label} must not contain NUL bytes"));
    }
    if raw.starts_with('-') || raw.starts_with('/') || raw.starts_with('\\') || raw.starts_with('&')
    {
        return Err(format!(
            "{label} {raw:?} has a disallowed leading character"
        ));
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err(format!("{label} {raw:?} must name a file, not a directory"));
    }
    let mut parts = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(part) => {
                if part.to_string_lossy().starts_with('-') {
                    return Err(format!(
                        "{label} {raw:?} must not contain a component starting with '-'"
                    ));
                }
                parts.push(part);
            }
            Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_)
            | Component::CurDir => {
                return Err(format!(
                    "{label} {raw:?} must be a normalized relative path inside project_dir"
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    Ok(parts)
}

fn validate_main_file<'a>(project_dir: &Path, raw: &'a str) -> Result<&'a str, String> {
    let parts = validate_safe_tex_rel_path(raw, "main_file")?;
    let canon_root =
        std::fs::canonicalize(project_dir).map_err(|e| format!("project_dir unavailable: {e}"))?;
    let mut cursor = canon_root.clone();
    let last_idx = parts.len().saturating_sub(1);
    for (idx, part) in parts.iter().enumerate() {
        cursor.push(part);
        let meta = std::fs::symlink_metadata(&cursor)
            .map_err(|_| format!("main_file {raw:?} not found in {}", project_dir.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "main_file {raw:?} must not be or traverse a symlink"
            ));
        }
        if idx < last_idx {
            if !meta.file_type().is_dir() {
                return Err(format!(
                    "main_file {raw:?} not found in {}",
                    project_dir.display()
                ));
            }
        } else if !meta.file_type().is_file() {
            return Err(format!("main_file {raw:?} must be a regular file"));
        }
    }
    let canon_file = std::fs::canonicalize(&cursor)
        .map_err(|_| format!("main_file {raw:?} not found in {}", project_dir.display()))?;
    if !canon_file.starts_with(&canon_root) {
        return Err(format!("main_file {raw:?} escapes project_dir"));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(&cursor)
        .map_err(|_| format!("main_file {raw:?} cannot be opened safely as a regular file"))?;
    let fd_meta = file
        .metadata()
        .map_err(|_| format!("main_file {raw:?} metadata unavailable"))?;
    if !fd_meta.file_type().is_file() {
        return Err(format!("main_file {raw:?} must be a regular file"));
    }
    Ok(raw)
}

fn resolve_compile_project_and_main(
    workspace: &Path,
    args: &Value,
) -> Result<(PathBuf, Option<String>), String> {
    let raw_target = args
        .get("project_dir")
        .or_else(|| args.get("tex_path"))
        .or_else(|| args.get("manuscript_path"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let resolved = resolve_confined_path(workspace, raw_target)?;
    if resolved.is_file()
        && resolved
            .extension()
            .is_some_and(|e| e == "tex" || e == "ltx")
    {
        let dir = resolved
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| workspace.to_path_buf());
        let fname = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        Ok((dir, fname))
    } else {
        Ok((resolved, None))
    }
}

fn run_paper_compile(
    workspace: &Path,
    _owner_user_id: u64,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let (project_dir, explicit_main) = resolve_compile_project_and_main(workspace, args)?;
    if !project_dir.is_dir() {
        return Err(format!(
            "project_dir does not exist: {} (call paper_frame first)",
            project_dir.display()
        ));
    }
    let meta = load_paper_meta(&project_dir);
    let default_main_owned = explicit_main
        .or_else(|| tofu_paper::tex_diagnostics::declared_entry_tex(&meta))
        .unwrap_or_else(|| "main.tex".to_string());
    let main_file = match args.get("main_file") {
        None | Some(Value::Null) => default_main_owned.as_str(),
        Some(Value::String(raw)) => raw.trim(),
        Some(_) => return Err("main_file must be a string".to_owned()),
    };
    let main_file = validate_main_file(&project_dir, main_file)?;
    let engine = args
        .get("engine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "pdflatex" | "xelatex" | "lualatex"))
        .unwrap_or("pdflatex");

    // Optional automatic zero-cost LaTeX sanitization on `sections/*.tex` before compiling!
    let auto_sanitize = args
        .get("auto_sanitize_sections")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut sanitized_files = Vec::new();
    if auto_sanitize {
        let bib_text = std::fs::read_to_string(project_dir.join("refs.bib")).unwrap_or_default();
        let allowed_bib = gates::bib_keys(&bib_text);
        let sections_dir = project_dir.join("sections");
        if sections_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&sections_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "tex") {
                        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        // Skip algorithm/callout helper files that start with `\begin{algorithm}` or `\par`
                        if fname.starts_with("alg_") || fname.starts_with("box_") {
                            continue;
                        }
                        if let Ok(raw) = std::fs::read_to_string(&path) {
                            let clean = gates::sanitize_section_latex(&raw, &allowed_bib);
                            if clean != raw.trim() && !clean.is_empty() {
                                let _ = std::fs::write(&path, format!("{clean}\n"));
                                sanitized_files.push(rel_display(workspace, &path));
                            }
                        }
                    }
                }
            }
        }
    }

    // Stage clean copy in temp dir and run multi-pass engine -> bibtex (if needed) -> 2x engine
    // so final `.log`, `.aux`, `.blg`, and `body_pages` (`\newlabel{tofu-pipeline-body-end}`) are exact!
    let stem = main_file
        .strip_suffix(".tex")
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let build_dir = tempfile::Builder::new()
        .prefix("tofu-paper-build-")
        .tempdir()
        .map_err(|e| format!("failed to stage paper build dir: {e}"))?;
    let build_path = build_dir.path();
    copy_project_for_build(&project_dir, build_path)
        .map_err(|e| format!("failed to stage paper build dir: {e}"))?;

    let (ok1, log1) = run_pdflatex_cmd(build_path, main_file, engine, 1);
    if !ok1 {
        let err_lines: Vec<&str> = log1
            .lines()
            .filter(|l| l.starts_with('!') || l.contains("LaTeX Error:") || l.starts_with("l."))
            .take(16)
            .collect();
        return Ok((
            json!({
                "ok": false,
                "error": if err_lines.is_empty() { log1.chars().take(1200).collect::<String>() } else { err_lines.join("\n") },
                "sanitized_sections": sanitized_files,
                "next_step_hint": "Read the LaTeX error diagnostic above, repair the offending section/figure/table file, and re-run `paper_compile`."
            })
            .to_string(),
            None,
        ));
    }

    // Run BibTeX whenever `.aux` declares `\bibdata` and `\citation`.
    let aux_after_1 =
        std::fs::read_to_string(build_path.join(format!("{stem}.aux"))).unwrap_or_default();
    if aux_after_1.contains("\\bibdata{")
        && aux_after_1.contains("\\citation{")
        && validate_safe_tex_rel_path(stem, "bibtex_stem").is_ok()
    {
        let mut cmd = toolchain::build_sandboxed_bibtex_command(build_path, stem);
        let _ = run_paper_subprocess(
            &mut cmd,
            toolchain::tex_compile_timeout(),
            toolchain::subprocess_output_max_bytes(),
            "paper_studio_bibtex",
        );
    }

    let (ok_final, log_final) =
        finish_reference_layout(|passes| run_pdflatex_cmd(build_path, main_file, engine, passes));
    if !ok_final {
        let err_lines: Vec<&str> = log_final
            .lines()
            .filter(|l| l.starts_with('!') || l.contains("LaTeX Error:") || l.starts_with("l."))
            .take(16)
            .collect();
        return Ok((
            json!({
                "ok": false,
                "error": if err_lines.is_empty() { log_final.chars().take(1200).collect::<String>() } else { err_lines.join("\n") },
                "sanitized_sections": sanitized_files,
                "next_step_hint": "Read the LaTeX error diagnostic above, repair the offending file, and re-run `paper_compile`."
            })
            .to_string(),
            None,
        ));
    }

    let built_pdf = build_path.join(format!("{stem}.pdf"));
    let pdf_out_path = project_dir.join(format!("{stem}.pdf"));
    if built_pdf.is_file() {
        std::fs::copy(&built_pdf, &pdf_out_path)
            .map_err(|e| format!("failed to copy compiled PDF: {e}"))?;
    }
    let aux_text = std::fs::read_to_string(build_path.join(format!("{stem}.aux"))).ok();
    let blg_text = std::fs::read_to_string(build_path.join(format!("{stem}.blg"))).ok();
    drop(build_dir);

    let mut compile_qa =
        gates::parse_compile_logs(&log_final, aux_text.as_deref(), blg_text.as_deref());
    let embedded_fonts_ok = pdf_out_path
        .is_file()
        .then(|| check_embedded_fonts(&pdf_out_path))
        .flatten();

    let preview_dpi = args
        .get("preview_dpi")
        .and_then(Value::as_u64)
        .map(|d| d.clamp(100, 220) as u32)
        .unwrap_or(150);
    let previews_dir = project_dir.join("previews");
    let _ = std::fs::create_dir_all(&previews_dir);
    let compile_log_path = previews_dir.join("compile.log");
    let _ = std::fs::write(&compile_log_path, &log_final);
    let page_pngs = if pdf_out_path.is_file() {
        render_pdf_pages(&pdf_out_path, &previews_dir, preview_dpi)
    } else {
        Vec::new()
    };
    let total_pages = if !page_pngs.is_empty() {
        page_pngs.len()
    } else {
        std::fs::read(&pdf_out_path)
            .ok()
            .map(|b| tofu_paper::pdf_text::extract_pdf_text(&b).0)
            .unwrap_or(0)
    };
    if total_pages > 0 {
        if let Some(obj) = compile_qa.as_object_mut() {
            obj.insert("total_pages".into(), json!(total_pages as u64));
        }
    }
    let body_pages = compile_qa["body_pages"]
        .as_u64()
        .filter(|&p| p > 0)
        .unwrap_or(total_pages as u64);

    let venue_label = meta["venue"].as_str().unwrap_or("");
    let stage = meta["stage"].as_str().unwrap_or("submission");
    let paper_type = meta["paper_type"].as_str().unwrap_or("long");
    let main_tex_str = std::fs::read_to_string(project_dir.join(main_file)).unwrap_or_default();
    let (two_column, visual_mode) =
        manuscript_visual_mode(&meta, venue_label, stage, &main_tex_str);
    let (visual_geometry_audit, graphic_geometry_audit) = if pdf_out_path.is_file() {
        match run_pdftotext_bbox(&pdf_out_path) {
            Some(xml) => (
                document_engine::audit_pdf_visual_geometry(&xml, visual_mode),
                run_mutool_graphic_audit(&pdf_out_path, &xml),
            ),
            None => {
                let reason = "pdftotext -bbox-layout produced no text geometry";
                (
                    document_engine::unverified_visual_geometry_audit(reason),
                    document_engine::unverified_graphic_geometry_audit(reason),
                )
            }
        }
    } else {
        (Value::Null, Value::Null)
    };
    let page_pixel_audits: Vec<Value> = page_pngs
        .iter()
        .enumerate()
        .filter_map(|(i, p)| audit_page_preview_png(p, i + 1, total_pages, two_column))
        .collect();
    let mut section_pairs: Vec<(String, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(project_dir.join("sections")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|ext| ext == "tex") {
                if let (Some(stem), Ok(s)) = (
                    p.file_stem().and_then(|n| n.to_str()),
                    std::fs::read_to_string(&p),
                ) {
                    section_pairs.push((stem.to_string(), s));
                }
            }
        }
    }
    let pdf_plain_text = std::fs::read(&pdf_out_path)
        .ok()
        .map(|b| tofu_paper::pdf_text::extract_manuscript_text(&b).unwrap_or_default());
    let catalogue = venue::shipped_catalogue();
    let venue_conformance = if !venue_label.is_empty() {
        venue::audit_venue_conformance(
            venue_label,
            stage,
            Some(paper_type),
            &main_tex_str,
            &section_pairs,
            Some(&compile_qa),
            pdf_plain_text.as_deref(),
            &catalogue,
        )
    } else {
        Value::Null
    };

    let sheet_path = compose_pages_contact_sheet(&page_pngs, &previews_dir.join("pages_sheet.jpg"));
    let attach_sheet = args
        .get("attach_sheet")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut staged = None;
    if attach_sheet {
        if let Some(ref sp) = sheet_path {
            if let Some(img) = load_sheet_as_verified_image(sp) {
                staged = Some((
                    format!(
                        "paper_compile multi-page contact sheet ({})",
                        rel_display(workspace, sp)
                    ),
                    img,
                ));
            }
        }
    }
    let geom_ok = visual_geometry_audit.is_null() || visual_geometry_audit["passed"] != false;
    let graphic_ok = graphic_geometry_audit.is_null() || graphic_geometry_audit["passed"] != false;
    let clean = compile_qa["clean"] == true && total_pages > 0 && geom_ok && graphic_ok;
    let page_rels: Vec<String> = page_pngs
        .iter()
        .map(|p| rel_display(workspace, p))
        .collect();
    let out = json!({
        "ok": true,
        "clean_qa": clean,
        "pdf_path": rel_display(workspace, &pdf_out_path),
        "total_pages": total_pages,
        "body_pages": body_pages,
        "embedded_fonts_ok": embedded_fonts_ok,
        "compile_qa": compile_qa,
        "visual_geometry_audit": visual_geometry_audit,
        "graphic_geometry_audit": graphic_geometry_audit,
        "page_pixel_audits": page_pixel_audits,
        "venue_conformance": venue_conformance,
        "compile_log": rel_display(workspace, &compile_log_path),
        "sanitized_sections": sanitized_files,
        "preview_pngs": page_rels,
        "contact_sheet": sheet_path.as_ref().map(|p| rel_display(workspace, p)),
        "attached_sheet_for_vision": staged.is_some(),
        "next_step_hint": if clean {
            "Visually inspect the attached multi-page contact sheet (use `inspect_image` on individual `previews/page-N.png` for close-up inspection), then run `paper_audit` to verify provenance, citations, venue conformance, prose craft, and publication depth."
        } else {
            "Fix every overfull box, undefined reference/citation, text overlap, or margin overflow reported in `compile_qa` / `visual_geometry_audit`, then re-run `paper_compile`."
        }
    });
    Ok((out.to_string(), staged))
}

// ── 6. `paper_audit` ─────────────────────────────────────────────────────

fn extract_pdf_plain_text(pdf_path: &Path) -> Option<String> {
    if !pdf_path.is_file() {
        return None;
    }
    let out = Command::new("pdftotext")
        .arg(pdf_path)
        .arg("-")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

fn load_or_refresh_bib_verification_cache(
    project_dir: &Path,
    bib_raw: &str,
    verify_online: bool,
) -> Option<std::collections::BTreeMap<String, Value>> {
    let cache_path = project_dir.join(".tofu/bib_verification_cache.json");
    let mut cache: std::collections::BTreeMap<String, Value> = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if verify_online {
        let records = pre_writing_gate::parse_bib_records(bib_raw);
        let mut updated = false;
        for r in records.iter().take(48) {
            if cache.contains_key(&r.key) {
                continue;
            }
            if let Some(ref doi) = r.doi {
                let url = format!(
                    "https://api.crossref.org/works/{}",
                    doi.trim().trim_start_matches("https://doi.org/")
                );
                if let Ok(bytes) = super::paper_domain::http_get_bytes(&url, 1024 * 1024) {
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                        let msg = &v["message"];
                        let title = msg["title"]
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let venue = msg["container-title"]
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let year = msg["issued"]["date-parts"]
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(Value::as_array)
                            .and_then(|a| a.first())
                            .and_then(Value::as_u64);
                        if !title.is_empty() {
                            cache.insert(
                                r.key.clone(),
                                json!({
                                    "source": "crossref",
                                    "title": title,
                                    "venue": venue,
                                    "year": year,
                                }),
                            );
                            updated = true;
                            continue;
                        }
                    }
                }
            }
            if !r.title.is_empty() {
                let encoded =
                    url::form_urlencoded::byte_serialize(r.title.as_bytes()).collect::<String>();
                let url = format!(
                    "https://api.openalex.org/works?search={encoded}&per-page=1&select=title,publication_year,primary_location"
                );
                if let Ok(bytes) = super::paper_domain::http_get_bytes(&url, 1024 * 1024) {
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(first) = v["results"].as_array().and_then(|a| a.first()) {
                            let title = first["title"].as_str().unwrap_or("").to_string();
                            let year = first["publication_year"].as_u64();
                            let venue = first["primary_location"]["source"]["display_name"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            if !title.is_empty() {
                                cache.insert(
                                    r.key.clone(),
                                    json!({
                                        "source": "openalex",
                                        "title": title,
                                        "venue": venue,
                                        "year": year,
                                    }),
                                );
                                updated = true;
                            }
                        }
                    }
                }
            }
        }
        if updated {
            if let Some(parent) = cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(raw) = serde_json::to_string_pretty(&cache) {
                let _ = std::fs::write(&cache_path, raw);
            }
        }
    }
    (!cache.is_empty()).then_some(cache)
}

/// Resolve a paper data/source path safely within `workspace`, checking `project_dir`-relative
/// paths first (e.g. `data/summary.json` under `paper/acl2027/`) and falling back to
/// `workspace`-relative paths.
pub(super) fn resolve_paper_source_path(
    workspace: &Path,
    project_dir: &Path,
    raw_p: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw_p.trim();
    if let Ok(rel_proj) = project_dir.strip_prefix(workspace) {
        let proj_rel_str = rel_proj.to_string_lossy().replace('\\', "/");
        let joined = if proj_rel_str.is_empty() || proj_rel_str == "." {
            trimmed.to_string()
        } else {
            format!(
                "{}/{}",
                proj_rel_str.trim_end_matches('/'),
                trimmed.trim_start_matches("./")
            )
        };
        if let Ok(cand) = resolve_confined_path(workspace, &joined) {
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    resolve_confined_path(workspace, trimmed)
}

/// Load explicit or auto-discovered frozen JSON/CSV source artifacts for four-way metric
/// reconciliation. Never silently drops explicit `source_files` entries; reports missing paths.
pub(super) fn load_paper_source_blobs(
    workspace: &Path,
    project_dir: &Path,
    explicit_source_files: Option<&Value>,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut blobs: Vec<(String, String)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    if let Some(files) = explicit_source_files.and_then(Value::as_array) {
        for item in files {
            if let Some(raw_p) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                match resolve_paper_source_path(workspace, project_dir, raw_p) {
                    Ok(p) if p.is_file() => {
                        if seen.insert(p.clone()) {
                            match std::fs::read_to_string(&p) {
                                Ok(txt) => blobs.push((raw_p.to_string(), txt)),
                                Err(_) => missing.push(raw_p.to_string()),
                            }
                        }
                    }
                    _ => missing.push(raw_p.to_string()),
                }
            }
        }
        return (blobs, missing);
    }

    // Auto-discover from `.tofu/metrics_lock.json` first.
    if let Ok(raw_lock) = std::fs::read_to_string(project_dir.join(".tofu/metrics_lock.json")) {
        if let Ok(lock_val) = serde_json::from_str::<Value>(&raw_lock) {
            if let Some(src_map) = lock_val.get("source_sha256").and_then(Value::as_object) {
                for rel_key in src_map.keys() {
                    if let Ok(p) = resolve_paper_source_path(workspace, project_dir, rel_key) {
                        if p.is_file() && seen.insert(p.clone()) {
                            if let Ok(txt) = std::fs::read_to_string(&p) {
                                blobs.push((rel_key.clone(), txt));
                            }
                        }
                    }
                }
            }
        }
    }
    if !blobs.is_empty() {
        return (blobs, missing);
    }

    // Fallback: auto-discover summary/results/metrics JSON files under `data/` and `results/` (depth <= 2).
    const MAX_AUTO_SOURCE_FILES: usize = 16;
    const MAX_AUTO_SOURCE_BYTES: u64 = 2 * 1024 * 1024;
    let mut cand_files: Vec<PathBuf> = Vec::new();
    for sub in ["data", "results"] {
        let dir = project_dir.join(sub);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten().take(48) {
            let p = entry.path();
            if p.is_file() {
                cand_files.push(p);
            } else if p.is_dir() {
                if let Ok(rd2) = std::fs::read_dir(&p) {
                    for e2 in rd2.flatten().take(24) {
                        let p2 = e2.path();
                        if p2.is_file() {
                            cand_files.push(p2);
                        }
                    }
                }
            }
        }
    }
    cand_files.sort();
    for p in cand_files {
        if blobs.len() >= MAX_AUTO_SOURCE_FILES {
            break;
        }
        let name = p
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_summary_json = name.ends_with(".json")
            && (name.contains("summary")
                || name.contains("result")
                || name.contains("metric")
                || name.contains("table")
                || name.contains("ablation"));
        if !is_summary_json {
            continue;
        }
        if p.metadata()
            .map(|m| m.len() <= MAX_AUTO_SOURCE_BYTES)
            .unwrap_or(false)
            && seen.insert(p.clone())
        {
            if let Ok(txt) = std::fs::read_to_string(&p) {
                let rel = p
                    .strip_prefix(project_dir)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| p.to_string_lossy().into_owned());
                blobs.push((rel, txt));
            }
        }
    }
    (blobs, missing)
}

fn run_paper_audit(ctx: &PaperStudioContext<'_>, args: &Value) -> Result<String, String> {
    let workspace = ctx.workspace;
    let raw_dir = args
        .get("project_dir")
        .or_else(|| args.get("tex_path"))
        .or_else(|| args.get("manuscript_path"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let resolved_input = resolve_confined_path(workspace, raw_dir)?;
    let project_dir = if resolved_input.is_file() {
        resolved_input
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(resolved_input)
    } else {
        resolved_input
    };
    if !project_dir.is_dir() {
        return Err(format!("project_dir not found: {}", project_dir.display()));
    }
    let meta = load_paper_meta(&project_dir);
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("audit");

    // Optional action: `verify_proofs` — adversarial theorem, proof & theory-to-algorithm counterexample check
    if action == "verify_proofs" {
        let main_rel = tofu_paper::tex_diagnostics::declared_entry_tex(&meta)
            .unwrap_or_else(|| "main.tex".to_owned());
        let main_path = project_dir.join(&main_rel);
        let assembled_full_tex = assemble_expanded_tex(&project_dir, &main_path);
        let extracted = proof_audit::extract_formal_claims(&assembled_full_tex);
        if extracted.formal_claim_count == 0 {
            return Ok(json!({
                "ok": true,
                "action": "verify_proofs",
                "not_applicable": true,
                "formal_claim_count": 0,
                "summary": "Manuscript contains no \\begin{theorem|proposition|lemma|corollary} blocks."
            })
            .to_string());
        }
        let panel_ctx = ctx.panel_ctx.ok_or_else(|| {
            "paper_audit(action='verify_proofs') requires an active PaperPanelContext with authorized model routes".to_string()
        })?;
        let receipt = super::paper_panel::run_adversarial_proof_verification(
            panel_ctx,
            &project_dir,
            &extracted,
            args,
        )?;
        let receipt_path = project_dir.join(".tofu/proof_audit.json");
        return Ok(json!({
            "ok": receipt.all_sound,
            "action": "verify_proofs",
            "receipt_path": rel_display(workspace, &receipt_path),
            "receipt": receipt,
        })
        .to_string());
    }

    // Optional action: `lock_metrics` — generate SHA-256-bound `generated_metrics.tex` + `.tofu/metrics_lock.json`
    if action == "lock_metrics" {
        let source_files: Vec<String> = args
            .get("source_files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if source_files.is_empty() {
            return Err(
                "paper_audit(action='lock_metrics') requires non-empty 'source_files' (JSON paths relative to project_dir)"
                    .to_string(),
            );
        }
        let out_tex = args
            .get("out_tex")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("generated_metrics.tex");
        let (tex_body, receipt) =
            metric_reconcile::build_metrics_lock(&project_dir, &source_files, out_tex)?;
        std::fs::write(project_dir.join(out_tex), &tex_body)
            .map_err(|e| format!("failed to write {out_tex}: {e}"))?;
        let lock_path = project_dir.join(".tofu/metrics_lock.json");
        if let Some(parent) = lock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(
            &lock_path,
            serde_json::to_string_pretty(&receipt).unwrap_or_default(),
        )
        .map_err(|e| format!("failed to write .tofu/metrics_lock.json: {e}"))?;
        return Ok(json!({
            "ok": true,
            "action": "lock_metrics",
            "generated_tex": rel_display(workspace, &project_dir.join(out_tex)),
            "lock_receipt_path": rel_display(workspace, &lock_path),
            "metric_count": receipt.metrics.len(),
            "source_sha256": receipt.source_sha256,
        })
        .to_string());
    }

    // Optional action: `pre_writing_gate` — 6-pillar experiment readiness & frontier currency kill-switch before drafting prose
    if action == "pre_writing_gate" {
        let venue_label = args
            .get("venue")
            .and_then(Value::as_str)
            .or_else(|| meta["venue"].as_str())
            .unwrap_or("ICML 2027");
        let meta_year = meta["venue_year"].as_u64().map(|y| y as u32);
        let target_year = args
            .get("target_year")
            .and_then(Value::as_u64)
            .map(|y| y as u32)
            .unwrap_or_else(|| pre_writing_gate::infer_target_year(venue_label, meta_year));
        let ev = pre_writing_gate::discover_pre_writing_evidence(
            &project_dir,
            venue_label,
            target_year,
            "",
        );
        let verdict = pre_writing_gate::audit_pre_writing_readiness(ev);
        return Ok(json!({
            "ok": verdict.ready_to_draft,
            "action": "pre_writing_gate",
            "verdict": verdict,
        })
        .to_string());
    }
    let venue_label = args
        .get("venue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta["venue"].as_str())
        .unwrap_or("");
    let stage = args
        .get("stage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta["stage"].as_str())
        .unwrap_or("submission");
    let paper_type = args
        .get("paper_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta["paper_type"].as_str())
        .unwrap_or("long");
    let page_limit = args
        .get("page_limit")
        .and_then(Value::as_u64)
        .or_else(|| meta["page_limit"].as_u64())
        .unwrap_or(8);

    // Resolve the manuscript entry and expand its \input/\include tree in
    // document reading order, collecting declared bibliography files from
    // \bibliography{...} / \addbibresource{...}.
    let main_rel = tofu_paper::tex_diagnostics::declared_entry_tex(&meta)
        .unwrap_or_else(|| "main.tex".to_owned());
    let main_path = project_dir.join(&main_rel);
    let (expanded_sources, collected_bibs) =
        tofu_paper::tex_diagnostics::expand_entry_sources(&project_dir, &main_rel)
            .unwrap_or_else(|_| (Vec::new(), Vec::new()));

    // Load bibliography: explicit `bib_path` wins; otherwise use the bibliography
    // files declared by the manuscript tree (multiple .bib files supported).
    let bib_files: Vec<(String, String)> = if let Some(raw_bib) = args
        .get("bib_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let resolved = resolve_confined_path(workspace, raw_bib)?;
        let text = std::fs::read_to_string(&resolved).unwrap_or_default();
        vec![(raw_bib.to_owned(), text)]
    } else {
        collected_bibs
            .iter()
            .map(|(rel, raw, _)| (rel.clone(), raw.clone()))
            .collect()
    };
    let bib_text = bib_files
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let bib_desc = if bib_files.is_empty() {
        "bibliography".to_owned()
    } else {
        bib_files
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let allowed_bib = gates::bib_keys(&bib_text);

    // Load optional provenance source files (`experiment_results.md`, CSVs, JSONs),
    // resolving `project_dir`-relative paths first and falling back to `workspace`.
    let mut source_corpus = Vec::new();
    if let Some(files) = args.get("source_files").and_then(Value::as_array) {
        for item in files {
            if let Some(raw_p) = item.as_str().filter(|s| !s.trim().is_empty()) {
                let p = resolve_paper_source_path(workspace, &project_dir, raw_p)?;
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    source_corpus.push(txt);
                }
            }
        }
    }
    let check_provenance = !source_corpus.is_empty();
    if check_provenance {
        // Only source cited publication years (`year = {YYYY}`), NEVER `.bib` volume/pages/number!
        source_corpus.push(gates::extract_bib_years_corpus(&bib_text));
    }

    // Collect sections in expanded document reading order (main + \input tree),
    // then append any unreferenced legacy `sections/*.tex` files.
    let mut ordered_sections: Vec<(String, String)> = Vec::new();
    let mut seen_section_ids: HashSet<String> = HashSet::new();
    let mut closure_rel_paths: HashSet<String> = HashSet::new();
    let mut figure_cited_keys: HashSet<String> = HashSet::new();
    for (idx, (rel, raw, _)) in expanded_sources.iter().enumerate() {
        let norm = rel.replace('\\', "/");
        closure_rel_paths.insert(norm.clone());
        // TikZ/PGFPlots standalone figure files (`figures/*.tex` or `figs/*.tex`) contain
        // coordinate identifiers (`p_left_ref`) and cm drawing coordinates (`5.21, 4.12`)
        // rather than prose; audit their citations here and their figure quality via
        // `pgfplots_figure_quality_audit` + `figure_depth_audit`, NOT prose lint/provenance.
        let is_tikz_figure_file = idx > 0
            && (norm.starts_with("figures/")
                || norm.contains("/figures/")
                || norm.starts_with("figs/")
                || norm.contains("/figs/"))
            && raw.contains("\\begin{tikzpicture}");
        if is_tikz_figure_file {
            for key in gates::cited_keys(raw) {
                figure_cited_keys.insert(key);
            }
            continue;
        }
        let id = if idx == 0 {
            "main".to_string()
        } else {
            let stem = Path::new(&norm)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&norm)
                .to_string();
            if seen_section_ids.contains(&stem) {
                norm.trim_end_matches(".tex").replace('/', "_")
            } else {
                stem
            }
        };
        if seen_section_ids.insert(id.clone()) {
            ordered_sections.push((id, raw.clone()));
        }
    }
    if ordered_sections.is_empty() {
        if let Ok(txt) = std::fs::read_to_string(&main_path) {
            ordered_sections.push(("main".to_string(), txt));
        }
    }
    let sections_dir = project_dir.join("sections");
    if sections_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&sections_dir) {
            let mut extra_paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "tex"))
                .collect();
            extra_paths.sort();
            for p in extra_paths {
                let Some(file_name) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let rel = format!("sections/{file_name}");
                if closure_rel_paths.contains(&rel) {
                    continue;
                }
                let (Some(stem), Ok(txt)) = (
                    p.file_stem().and_then(|s| s.to_str()),
                    std::fs::read_to_string(&p),
                ) else {
                    continue;
                };
                if seen_section_ids.insert(stem.to_string()) {
                    ordered_sections.push((stem.to_string(), txt));
                }
            }
        }
    }

    // Collect figures & tables
    let mut figures_vec: Vec<(String, String)> = Vec::new();
    let figures_dir = project_dir.join("figures");
    if figures_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&figures_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|ext| ext == "tex") {
                    if let (Some(name), Ok(txt)) = (
                        p.file_name().and_then(|s| s.to_str()),
                        std::fs::read_to_string(&p),
                    ) {
                        figures_vec.push((name.to_string(), txt));
                    }
                }
            }
        }
    }
    let mut tables_vec: Vec<(String, String)> = Vec::new();
    let mut float_labels: Vec<String> = Vec::new();
    static RE_LBL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re_lbl = RE_LBL.get_or_init(|| {
        regex::Regex::new(r"\\label\{([^{}]+)\}").expect("valid static regex: latex_label")
    });
    let tables_dir = project_dir.join("tables");
    if tables_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&tables_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|ext| ext == "tex") {
                    if let (Some(name), Ok(txt)) = (
                        p.file_name().and_then(|s| s.to_str()),
                        std::fs::read_to_string(&p),
                    ) {
                        for cap in re_lbl.captures_iter(&txt) {
                            float_labels.push(cap[1].trim().to_string());
                        }
                        tables_vec.push((name.to_string(), txt));
                    }
                }
            }
        }
    }
    for (_, ftex) in &figures_vec {
        for cap in re_lbl.captures_iter(ftex) {
            float_labels.push(cap[1].trim().to_string());
        }
    }
    // Also extract every `\begin{table}` / `\begin{table*}` inlined directly in non-appendix
    // section `.tex` files so inline manuscript tables never bypass `booktabs_table_quality_audit`.
    let existing_table_labels: HashSet<String> = float_labels.iter().cloned().collect();
    for (sid, tex) in &ordered_sections {
        if sid.to_ascii_lowercase().contains("appendix") {
            continue;
        }
        for (tname, tblock) in extract_inline_tables_from_tex(sid, tex) {
            let block_labels: Vec<String> = re_lbl
                .captures_iter(&tblock)
                .map(|c| c[1].trim().to_string())
                .collect();
            if !block_labels.is_empty()
                && block_labels
                    .iter()
                    .all(|l| existing_table_labels.contains(l))
            {
                continue;
            }
            for l in block_labels {
                float_labels.push(l);
            }
            tables_vec.push((tname, tblock));
        }
    }

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut syntax_issues = Vec::new();
    let mut prose_issues = Vec::new();
    let mut provenance_issues = Vec::new();
    let mut missing_citations = HashSet::new();
    let mut sec_json_rows = Vec::new();
    let mut sec_map_val = serde_json::Map::new();

    let has_child_sections = ordered_sections.iter().any(|(sid, _)| sid != "main");
    for (sid, tex) in &ordered_sections {
        sec_json_rows.push(json!({"id": sid, "latex": tex}));
        sec_map_val.insert(sid.clone(), json!(tex));

        // 1. LaTeX syntax + tabular column audit
        for err in gates::latex_syntax_errors(tex) {
            syntax_issues.push(format!("{sid}: {err}"));
        }
        for err in document_engine::latex_syntax_audit(sid, tex, true) {
            if !syntax_issues.iter().any(|s| s == &err) {
                syntax_issues.push(err);
            }
        }

        // 2. Prose craft (anti-AI-slop, throat-clearing, fences, transition stuffing)
        for issue in writing_craft::lint_academic_prose(sid, tex) {
            prose_issues.push(format!("{sid}: {issue}"));
        }

        // 3. Citations vs refs.bib
        for key in gates::cited_keys(tex) {
            if !allowed_bib.contains(&key) {
                missing_citations.insert(key);
            }
        }

        // 4. Smart numeric provenance vs supplied source_files. When the
        // manuscript delegates body sections to files, `main.tex` is a layout
        // preamble (float fractions, font sizes, etc.) rather than prose.
        if check_provenance && !(sid == "main" && has_child_sections) {
            let unsourced = gates::unsourced_numbers(tex, &source_corpus);
            if !unsourced.is_empty() {
                provenance_issues.push(format!(
                    "{sid}: unsourced empirical number(s): {:?}",
                    unsourced.into_iter().take(8).collect::<Vec<_>>()
                ));
            }
        }
    }

    for key in figure_cited_keys {
        if !allowed_bib.contains(&key) {
            missing_citations.insert(key);
        }
    }

    errors.extend(syntax_issues.iter().cloned());
    errors.extend(provenance_issues.iter().cloned());
    if !missing_citations.is_empty() {
        let mut sorted: Vec<String> = missing_citations.into_iter().collect();
        sorted.sort();
        errors.push(format!("cited keys missing from {bib_desc}: {sorted:?}"));
    }

    // 5. Figure & Table quality audits
    let figure_audit = document_engine::pgfplots_figure_quality_audit(&figures_vec);
    if let Some(arr) = figure_audit["errors"].as_array() {
        for e in arr {
            if let Some(s) = e.as_str() {
                errors.push(s.to_string());
            }
        }
    }
    if let Some(arr) = figure_audit["warnings"].as_array() {
        for w in arr {
            if let Some(s) = w.as_str() {
                warnings.push(s.to_string());
            }
        }
    }
    let table_audit = document_engine::booktabs_table_quality_audit_in_project(
        &tables_vec,
        ordered_sections.iter().map(|(_, tex)| tex.as_str()),
    );
    if let Some(arr) = table_audit["errors"].as_array() {
        for e in arr {
            if let Some(s) = e.as_str() {
                errors.push(s.to_string());
            }
        }
    }
    if let Some(arr) = table_audit["warnings"].as_array() {
        for w in arr {
            if let Some(s) = w.as_str() {
                warnings.push(s.to_string());
            }
        }
    }

    // 6. Promise-to-table & ablation completeness: include `main.tex`, `tables/*.tex`, and
    // `figures/*.tex` in the label/cross-reference universe so `\ref{sec:method}` and
    // `\ref{tab:main}` defined in `main.tex` / `tables/` never trigger false unresolved warnings!
    let mut ref_universe = sec_map_val.clone();
    if let Ok(main_txt) = std::fs::read_to_string(&main_path) {
        ref_universe.insert("_main".to_string(), json!(main_txt));
    }
    if tables_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&tables_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|ext| ext == "tex") {
                    if let (Some(stem), Ok(txt)) = (
                        p.file_stem().and_then(|s| s.to_str()),
                        std::fs::read_to_string(&p),
                    ) {
                        ref_universe.insert(format!("_table_{stem}"), json!(txt));
                    }
                }
            }
        }
    }
    for (fname, ftex) in &figures_vec {
        ref_universe.insert(format!("_figure_{fname}"), json!(ftex));
    }
    let required_arms: Vec<String> = args
        .get("required_arms")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let ablation_audit =
        document_engine::promise_table_ablation_audit(&ref_universe, &required_arms);
    if let Some(arr) = ablation_audit["errors"].as_array() {
        for e in arr {
            if let Some(s) = e.as_str() {
                errors.push(s.to_string());
            }
        }
    }
    if let Some(arr) = ablation_audit["warnings"].as_array() {
        for w in arr {
            if let Some(s) = w.as_str() {
                warnings.push(s.to_string());
            }
        }
    }

    // 7. Empirical CCF-A Best Paper depth, equation, citation & orphan-float audit
    let depth_audit =
        writing_craft::audit_manuscript_depth(&sec_json_rows, page_limit, &float_labels);
    if let Some(arr) = depth_audit["warnings"].as_array() {
        for w in arr {
            if let Some(s) = w.as_str() {
                warnings.push(s.to_string());
            }
        }
    }
    warnings.extend(prose_issues.iter().cloned());

    // 8. Venue conformance & compiled PDF visual geometry audit (if main.tex / main.pdf exist)
    let main_tex_str = std::fs::read_to_string(&main_path).unwrap_or_default();
    if let Some(note) = writing_craft::title_scope_advice(&main_tex_str) {
        warnings.push(note.to_owned());
    }
    // Inline abstracts and disclosures can coexist with separate section files.
    for (id, tex) in &ordered_sections {
        for note in writing_craft::evidence_review_advice(tex) {
            warnings.push(format!("{id}: {note}"));
        }
    }
    let section_pairs: Vec<(String, String)> = ordered_sections.clone();
    let main_aux_text = std::fs::read_to_string(main_path.with_extension("aux")).ok();
    let mut compile_log_qa = std::fs::read_to_string(project_dir.join("previews/compile.log"))
        .or_else(|_| std::fs::read_to_string(main_path.with_extension("log")))
        .ok()
        .map(|log| gates::parse_compile_logs(&log, main_aux_text.as_deref(), None));
    let main_pdf_path = {
        let stem_pdf = main_path.with_extension("pdf");
        if stem_pdf.is_file() {
            stem_pdf
        } else {
            project_dir.join("main.pdf")
        }
    };
    let pdf_bytes_opt = main_pdf_path
        .is_file()
        .then(|| std::fs::read(&main_pdf_path).ok())
        .flatten();
    if let (Some(ref mut qa), Some(ref bytes)) = (&mut compile_log_qa, &pdf_bytes_opt) {
        let (pages, _) = tofu_paper::pdf_text::extract_pdf_text(bytes);
        if pages > 0 {
            if let Some(obj) = qa.as_object_mut() {
                obj.insert("total_pages".into(), json!(pages as u64));
            }
        }
    }
    let pdf_plain_text = pdf_bytes_opt
        .as_deref()
        .map(|b| tofu_paper::pdf_text::extract_manuscript_text(b).unwrap_or_default());
    let catalogue = venue::shipped_catalogue();
    let venue_conformance = if !venue_label.is_empty() && !main_tex_str.is_empty() {
        let vc = venue::audit_venue_conformance(
            venue_label,
            stage,
            Some(paper_type),
            &main_tex_str,
            &section_pairs,
            compile_log_qa.as_ref(),
            pdf_plain_text.as_deref(),
            &catalogue,
        );
        if let Some(arr) = vc["errors"].as_array() {
            for e in arr {
                if let Some(s) = e.as_str() {
                    errors.push(s.to_string());
                }
            }
        }
        if let Some(arr) = vc["warnings"].as_array() {
            for w in arr {
                if let Some(s) = w.as_str() {
                    warnings.push(s.to_string());
                }
            }
        }
        vc
    } else {
        Value::Null
    };
    let completeness_audit = if !venue_label.is_empty() && !main_tex_str.is_empty() {
        let ca = paper_depth::audit_manuscript_completeness(
            venue_label,
            paper_type,
            venue_conformance["page_limit"]
                .as_u64()
                .unwrap_or(page_limit),
            &main_tex_str,
            &section_pairs,
            compile_log_qa.as_ref(),
            pdf_plain_text.as_deref(),
        );
        if ca.active {
            for e in &ca.blocking_errors {
                errors.push(e.clone());
            }
            for w in &ca.warnings {
                warnings.push(w.clone());
            }
        }
        serde_json::to_value(ca).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let (visual_geometry_audit, graphic_geometry_audit) = if main_pdf_path.is_file() {
        let (_, visual_mode) = manuscript_visual_mode(&meta, venue_label, stage, &main_tex_str);
        let pdf_audits = match run_pdftotext_bbox(&main_pdf_path) {
            Some(xml) => (
                document_engine::audit_pdf_visual_geometry(&xml, visual_mode),
                run_mutool_graphic_audit(&main_pdf_path, &xml),
            ),
            None => {
                let reason = "pdftotext -bbox-layout produced no text geometry";
                (
                    document_engine::unverified_visual_geometry_audit(reason),
                    document_engine::unverified_graphic_geometry_audit(reason),
                )
            }
        };
        let (vga, gga) = pdf_audits;
        {
            if gga["passed"] == false {
                if let Some(gb) = gga["blocking_errors"].as_array() {
                    for b in gb {
                        if let Some(s) = b.as_str().filter(|s| !s.is_empty()) {
                            errors.push(format!("pdf.graphic-overlap: {s}"));
                        }
                    }
                }
            }
            if vga["unverified"].as_bool() == Some(true) {
                if let Some(arr) = vga["blocking_errors"].as_array() {
                    for b in arr {
                        if let Some(s) = b.as_str().filter(|s| !s.is_empty()) {
                            errors.push(format!("pdf.visual-geometry: {s}"));
                        }
                    }
                }
            }
            if vga["total_text_overlaps"].as_u64().unwrap_or(0) > 0 {
                errors.push(format!(
                    "pdf.visual-overlap: {} colliding text bounding-box pair(s) detected in compiled main.pdf",
                    vga["total_text_overlaps"].as_u64().unwrap_or(0)
                ));
            }
            if vga["margin_overflows"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                errors.push(format!(
                    "pdf.margin-overflow: {} word(s) intrude into page margins in compiled main.pdf",
                    vga["margin_overflows"].as_array().map_or(0, Vec::len)
                ));
            }
            let mut promoted_layout_warnings: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            if let Some(findings) = vga["layout_findings"].as_array() {
                for finding in findings {
                    if finding["severity"].as_str() == Some("error") {
                        let code = finding["code"].as_str().unwrap_or("layout");
                        let msg = finding["message"].as_str().unwrap_or("");
                        errors.push(format!("pdf.layout.{code}: {msg}"));
                        promoted_layout_warnings.insert(format!("[{code}] {msg}"));
                    }
                }
            }
            if let Some(arr) = vga["warnings"].as_array() {
                for w in arr {
                    if let Some(s) = w.as_str() {
                        if !promoted_layout_warnings.contains(s) {
                            warnings.push(s.to_string());
                        }
                    }
                }
            }
        }
        (vga, gga)
    } else {
        (Value::Null, Value::Null)
    };

    // 8b. Unified paper-depth volume/substance check (`tofu_research::research::paper_depth`).
    let body_words_count: u64 = depth_audit["total_body_words"]
        .as_u64()
        .or_else(|| depth_audit["total_words"].as_u64())
        .unwrap_or(0);
    let body_figs_count: u64 = depth_audit["main_body_figures"].as_u64().unwrap_or(0);
    let body_tabs_count: u64 = ordered_sections
        .iter()
        .filter(|(sid, _)| !sid.contains("appendix"))
        .map(|(_, tex)| tex.matches("\\begin{table").count() as u64)
        .sum();
    let paper_depth_audit = paper_depth::audit_paper_depth(&PaperDepthInput {
        venue: if venue_label.is_empty() {
            "ccf-a".to_string()
        } else {
            venue_label.to_string()
        },
        measure_source: Some("tex_prose_words".to_string()),
        body_words: (body_words_count > 0).then_some(body_words_count),
        body_figures: Some(body_figs_count),
        body_tables: Some(body_tabs_count),
        appendix_present: Some(
            ordered_sections
                .iter()
                .any(|(sid, _)| sid.contains("appendix")),
        ),
        appendix_substance: AppendixSubstance::default(),
        padding: PaddingMetrics::default(),
        ..PaperDepthInput::default()
    });
    for f in &paper_depth_audit.findings {
        warnings.push(format!("paper_depth.{}: {}", f.code, f.message));
    }

    // 8c. Empirical 22-paper CCF-A Best/Oral publication-craft audit (abstract density/format,
    // anti-experiment-report prose, slogan repetition, spacing cramming hacks, inline table
    // cramming, and wide figure* width utilization).
    let assembled_full_tex = assemble_expanded_tex(&project_dir, &main_path);
    let publication_craft_audit = exemplar_study::audit_publication_craft(&assembled_full_tex);
    for b in &publication_craft_audit.blocking_errors {
        errors.push(b.clone());
    }
    for w in &publication_craft_audit.warnings {
        warnings.push(w.clone());
    }

    // 8d. Unified figure style/receipt check (`.tofu/figure_audits.json` SHA-256 verified)
    // plus strict coverage check ensuring EVERY main-body `\includegraphics` figure is audited.
    let receipt_store = figure_audit_receipt::load_receipt_store(&project_dir);
    let mut receipt_inputs: Vec<(String, FigureAuditInput)> = Vec::new();
    let mut verified_asset_paths: HashSet<String> = HashSet::new();
    for entry in receipt_store.entries.values() {
        if let Some(verified) = figure_audit_receipt::verified_receipt_for_asset_unbound(
            &receipt_store,
            &project_dir,
            &entry.asset_rel_path,
        ) {
            verified_asset_paths.insert(verified.asset_rel_path.replace('\\', "/"));
            let name = verified
                .figure_label
                .clone()
                .unwrap_or_else(|| verified.asset_rel_path.clone());
            receipt_inputs.push((name, verified.to_audit_input()));
        }
    }
    let main_body_graphics = extract_main_body_graphic_paths(&project_dir, &main_path);
    let mut unverified_main_body_figures: Vec<String> = Vec::new();
    for rel_graphic in &main_body_graphics {
        let norm = rel_graphic.trim_start_matches("./");
        let is_verified = verified_asset_paths.iter().any(|v| {
            let vn = v.trim_start_matches("./");
            vn == norm || vn.ends_with(&format!("/{norm}")) || norm.ends_with(&format!("/{vn}"))
        });
        if !is_verified {
            unverified_main_body_figures.push(rel_graphic.clone());
            errors.push(format!(
                "figure.unverified_manuscript_figure: main-body graphic '{rel_graphic}' has no fresh SHA-256 audit receipt — inspect it via `paper_figure(action='inspect', path='{rel_graphic}')` or render via `paper_figure(action='compose_figure'|'render_html')`"
            ));
        }
    }
    let figure_style_audit = if !receipt_inputs.is_empty() {
        let summary = figure_depth_audit::audit_figures_with_style(&receipt_inputs);
        for b in &summary.blocking_errors {
            errors.push(b.clone());
        }
        serde_json::to_value(summary).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    // 8e. Tamper-proof Dual-Channel Visual Jury receipts (`.tofu/figure_visual_audits.json`).
    // Blocks immediately if any main-body figure has a failed/stale visual receipt OR when
    // `require_visual_audit=true`; warns clearly when receipts have not yet been generated offline.
    let require_visual_audit = args
        .get("require_visual_audit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let visual_audit_file_present = project_dir
        .join(figure_visual_audit_receipt::FIGURE_VISUAL_AUDIT_REL_PATH)
        .is_file();
    let figure_visual_audit = if !main_body_graphics.is_empty() {
        let cov = figure_visual_audit_receipt::audit_main_body_visual_receipts(
            &project_dir,
            &main_body_graphics,
            false,
        );
        if require_visual_audit || visual_audit_file_present {
            for b in &cov.blocking_errors {
                errors.push(b.clone());
            }
        } else if !cov.passed {
            for m in &cov.missing_or_stale_figures {
                warnings.push(format!(
                    "figure_visual_audit.pending: main-body graphic '{m}' has no dual-channel visual jury sign-off yet; run `paper_figure(action='workshop'|'visual_audit')` or `paper_panel_review(action='blind_figure_check')` (enforced as a hard blocker in `paper_panel_review`)"
                ));
            }
        }
        serde_json::to_value(cov).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    // 9. BibTeX local + authoritative integrity & venue-inflation audit
    let mut bib_entries = Vec::new();
    for (name, text) in &bib_files {
        bib_entries.extend(bib_citations::collect_bib_entries(text, name));
    }
    let mut malformed_bib = Vec::new();
    for e in &bib_entries {
        let k = e["key"].as_str().unwrap_or("");
        if e["author"].as_str().unwrap_or("").is_empty()
            || e["title"].as_str().unwrap_or("").is_empty()
            || e["year"].as_str().unwrap_or("").is_empty()
        {
            malformed_bib.push(k.to_string());
        }
    }
    if !malformed_bib.is_empty() {
        warnings.push(format!(
            "{bib_desc} entries missing author/title/year: {malformed_bib:?}"
        ));
    }
    let verify_bib_online = args
        .get("verify_bib_online")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bib_cache =
        load_or_refresh_bib_verification_cache(&project_dir, &bib_text, verify_bib_online);
    let bib_integrity_audit =
        pre_writing_gate::audit_bibtex_integrity(&bib_text, bib_cache.as_ref());
    for e in &bib_integrity_audit.blocking_errors {
        errors.push(e.clone());
    }
    for w in &bib_integrity_audit.venue_inflation_warnings {
        warnings.push(w.clone());
    }

    // 10. PDF Physical Layout & Float Physics Audit (`pdftotext -bbox-layout`)
    let pdf_layout_physics_audit = if main_pdf_path.is_file() {
        let eff_limit = venue_conformance["page_limit"]
            .as_u64()
            .unwrap_or(page_limit) as u32;
        let body_end_p = completeness_audit["body_pages"].as_u64().map(|p| p as u32);
        let aux_raw_for_app = std::fs::read_to_string(main_path.with_extension("aux")).ok();
        let app_start_p = aux_raw_for_app.as_deref().and_then(|aux| {
            let marker = "\\newlabel{tofu-pipeline-appendix-start}{{";
            let idx = aux.find(marker)?;
            let rest = &aux[idx + marker.len()..];
            let sep = rest.find("}{")?;
            let after_sep = &rest[sep + 2..];
            let end = after_sep.find('}')?;
            after_sep[..end].trim().parse::<u32>().ok()
        });
        if let Some(phys) = pdf_layout_physics::audit_pdf_file_layout_physics(
            &main_pdf_path,
            venue_label,
            eff_limit,
            body_end_p,
            app_start_p,
        ) {
            for e in &phys.blocking_errors {
                errors.push(e.clone());
            }
            for w in &phys.warnings {
                warnings.push(w.clone());
            }
            serde_json::to_value(phys).unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    // 11. Four-Way Claim-Metric-Table-Figure-Source Reconciliation + Metric Macro Lock verification
    let mut figure_pdf_texts: Vec<(String, String)> = Vec::new();
    for rel_graphic in &main_body_graphics {
        let candidate = project_dir.join(rel_graphic);
        let pdf_cand = if candidate.extension().is_some_and(|e| e == "pdf") {
            candidate
        } else {
            candidate.with_extension("pdf")
        };
        if let Some(txt) = extract_pdf_plain_text(&pdf_cand) {
            figure_pdf_texts.push((rel_graphic.clone(), txt));
        }
    }
    let (source_blobs_reconcile, missing_reconcile_sources) =
        load_paper_source_blobs(workspace, &project_dir, args.get("source_files"));
    for miss in &missing_reconcile_sources {
        warnings.push(format!(
            "reconcile.missing_source_file: declared source_file '{miss}' could not be read under project_dir or workspace"
        ));
    }
    let metrics_lock_status = metric_reconcile::verify_metrics_lock(&project_dir);
    let four_way_reconciliation = metric_reconcile::reconcile_manuscript_four_way(
        &assembled_full_tex,
        &figure_pdf_texts,
        &source_blobs_reconcile,
        metrics_lock_status.present.then_some(metrics_lock_status),
    );
    for e in &four_way_reconciliation.blocking_errors {
        errors.push(e.clone());
    }
    for w in &four_way_reconciliation.warnings {
        warnings.push(w.clone());
    }

    // 11b. Adversarial Formal Theorem & Proof Audit receipt (`.tofu/proof_audit.json`)
    let proof_audit_coverage =
        proof_audit::evaluate_proof_audit_receipt(&project_dir, &assembled_full_tex);
    for e in &proof_audit_coverage.blocking_errors {
        errors.push(e.clone());
    }
    for w in &proof_audit_coverage.warnings {
        warnings.push(w.clone());
    }

    // 12. Top-5 Concurrent Novelty Delta Matrix & Pre-Writing Readiness / Model+Dataset Currency Gate
    let novelty_delta_matrix =
        std::fs::read_to_string(project_dir.join(".tofu/paper_novelty_audit.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|nov| pre_writing_gate::build_novelty_delta_matrix(&nov, &assembled_full_tex, 5));
    let target_year = args
        .get("target_year")
        .and_then(Value::as_u64)
        .map(|y| y as u32)
        .unwrap_or_else(|| {
            pre_writing_gate::infer_target_year(
                venue_label,
                meta["venue_year"].as_u64().map(|y| y as u32),
            )
        });
    let pre_writing_readiness = pre_writing_gate::audit_pre_writing_readiness(
        pre_writing_gate::discover_pre_writing_evidence(
            &project_dir,
            venue_label,
            target_year,
            &assembled_full_tex,
        ),
    );
    // Hard-block manuscripts whose main experiments rely solely on superseded legacy backbones
    // or legacy-only benchmarks without contemporary peer-frontier coverage.
    for gap in &pre_writing_readiness.currency_blocking_gaps {
        errors.push(gap.clone());
    }
    // Pillar 7 scientific bar: block efficiency/latency claims completely devoid of execution-cost
    // accounting, and surface causal-inertness / reimplementation-only warnings.
    for gap in &pre_writing_readiness.evidence.scientific_bar.blocking_gaps {
        errors.push(gap.clone());
    }
    for w in &pre_writing_readiness.evidence.scientific_bar.warnings {
        warnings.push(w.clone());
    }

    let submission_policy = super::submission_policy::evaluate_optional(workspace, args, false)?;
    let ready = errors.is_empty();
    let mut out = json!({
        "ok": true,
        "ready_for_submission": ready,
        "errors": errors,
        "warnings": warnings,
        "syntax_issues": syntax_issues,
        "prose_issues": prose_issues,
        "provenance_checked": check_provenance,
        "provenance_issues": provenance_issues,
        "figure_audit": figure_audit,
        "figure_style_audit": figure_style_audit,
        "figure_visual_audit": figure_visual_audit,
        "unverified_main_body_figures": unverified_main_body_figures,
        "table_audit": table_audit,
        "ablation_audit": ablation_audit,
        "depth_audit": depth_audit,
        "paper_depth_audit": paper_depth_audit,
        "publication_craft_audit": publication_craft_audit,
        "completeness_audit": completeness_audit,
        "pdf_layout_physics": pdf_layout_physics_audit,
        "four_way_reconciliation": four_way_reconciliation,
        "proof_audit": proof_audit_coverage,
        "scientific_bar_audit": pre_writing_readiness.evidence.scientific_bar,
        "bib_integrity_audit": bib_integrity_audit,
        "novelty_delta_matrix": novelty_delta_matrix,
        "pre_writing_readiness": pre_writing_readiness,
        "venue_conformance": venue_conformance,
        "visual_geometry_audit": visual_geometry_audit,
        "graphic_geometry_audit": graphic_geometry_audit,
        "bib_entry_count": bib_entries.len(),
        "next_step_hint": if ready && warnings.is_empty() {
            "Automated checks passed. Inspect the rendered pages and assess the contribution against the closest work before submission."
        } else if ready {
            "Review the remaining warnings against the manuscript. Recompile and repeat the audit after edits."
        } else {
            "Fix every item in `errors` (LaTeX syntax, unsourced numbers, missing citations, superseded main-experiment backbones or legacy-only benchmarks, venue conformance, visual overlaps, or required ablation arms) and re-run `paper_compile` + `paper_audit`."
        }
    });
    if let Some(policy) = submission_policy {
        out["submission_policy"] = policy;
    }
    Ok(out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn algorithm_preview_unverified_cannot_be_ok() {
        let ok_pixel = json!({"edge_clipped": false});
        let unverified = document_engine::unverified_visual_geometry_audit("pdftotext failed");
        assert!(!algorithm_preview_ok(Some(true), &unverified, &ok_pixel));
        assert!(!algorithm_preview_ok(
            None,
            &json!({"passed": true}),
            &ok_pixel
        ));
        assert!(!algorithm_preview_ok(
            Some(true),
            &json!({"passed": true}),
            &json!({"edge_clipped": true})
        ));
        assert!(!algorithm_preview_ok(
            Some(true),
            &json!({"passed": true}),
            &Value::Null
        ));
        assert!(algorithm_preview_ok(
            Some(true),
            &json!({"passed": true, "unverified": false}),
            &ok_pixel
        ));
    }

    #[test]
    fn overview_at_column_width_reflows_the_shared_input_in_the_interactive_tool() {
        let ws = std::env::temp_dir().join(format!("paper-column-{}", std::process::id()));
        std::fs::create_dir(&ws).unwrap();
        let (out, _) = run_paper_figure(
            &ws,
            &json!({"out_path":"figures/overview.tex","label":"fig:overview",
            "wide":false,"compile_preview":false,"caption":"An explicit contrast.",
            "spec":{"kind":"paradigm_contrast","prior_title":"Prior","ours_title":"Proposed",
            "prior_steps":["Same input","Drop"],"ours_steps":["Same input","Pool"],
            "failure_callout":"Lost mass","invariant_callout":"Preserved mass"}}),
        )
        .unwrap();
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["wide"], false);
        let tex = std::fs::read_to_string(ws.join("figures/overview.tex")).unwrap();
        assert_eq!(tex.matches("Same input").count(), 1);
        assert!(tex.contains(r"\linewidth"));
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn paper_studio_reviews_inherited_claims_without_certifying_them() {
        let ws = std::env::temp_dir().join(format!("tofu-paper-evidence-{}", std::process::id()));
        let paper = ws.join("paper");
        std::fs::create_dir_all(&paper).unwrap();
        std::fs::write(paper.join("main.tex"), "We use post-cutoff documents.").unwrap();
        for split in [false, true] {
            if split {
                std::fs::create_dir_all(paper.join("sections")).unwrap();
                std::fs::write(
                    paper.join("sections/ethics.tex"),
                    "Human authors verified every reported statistic.",
                )
                .unwrap();
            }
            let (raw, _) =
                run_paper_studio_tool(&ws, 1, "paper_audit", &json!({"project_dir":"paper"}))
                    .unwrap();
            let v: Value = serde_json::from_str(&raw).unwrap();
            let notes = v["warnings"].as_array().unwrap();
            assert_eq!(
                notes
                    .iter()
                    .filter(|s| s.as_str().unwrap().contains("redirect"))
                    .count(),
                1,
                "{v}"
            );
            assert_eq!(
                notes
                    .iter()
                    .any(|s| s.as_str().unwrap().contains("author confirmation")),
                split
            );
            assert!(!v["errors"].to_string().contains("redirect"));
        }
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn paper_studio_consumes_the_line_number_map_before_publishing() {
        let stale = "Package lineno Warning: Line number reference failed, re-run to get it right.";
        let mut passes = [(true, stale.to_string()), (true, "stable".to_string())].into_iter();
        assert_eq!(
            finish_reference_layout(|_| passes.next().unwrap()),
            (true, "stable".to_string())
        );
        let mut stable = [(true, "stable".to_string())].into_iter();
        assert!(finish_reference_layout(|_| stable.next().unwrap()).0);
        let mut failure = [(false, stale.to_string())].into_iter();
        assert!(!finish_reference_layout(|_| failure.next().unwrap()).0);
        assert!(!finish_reference_layout(|_| (true, stale.to_string())).0);
    }

    #[test]
    fn paper_studio_rejects_invalid_observations_before_overwriting_a_chart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.tex");
        std::fs::write(&path, "reviewed").unwrap();
        let err = run_paper_figure(
            dir.path(),
            &json!({
                "out_path":"figure.tex","csv_text":"series,x,y\nA,10,70\nB,10,NaN\nC,10,90"
            }),
        )
        .err()
        .unwrap();
        assert!(err.contains("record 3, column 3"), "{err}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "reviewed");
    }

    #[test]
    fn paper_studio_frame_figure_table_algorithm_compile_and_audit_end_to_end() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-paper-studio-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("experiment_results.md"),
            "LongBench-v2 and RULER-128K QA: SpecFold 82.1 +/- 0.8 vs SnapKV 63.4 +/- 1.5 (+18.7 pts). Latency: 14.2 ms vs 21.4 ms.",
        )
        .unwrap();
        std::fs::write(
            ws.join("refs.bib"),
            "@inproceedings{li2024,\n  title={SnapKV: LLM Knows What You are Looking for Before Generation},\n  author={Yuhong Li and others},\n  booktitle={NeurIPS},\n  year={2024}\n}\n",
        )
        .unwrap();

        // 1. Frame
        let (frame_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_frame",
            &json!({
                "project_dir": "paper",
                "venue": "ICML 2026",
                "title": "SpecFold: Spectral-Invariant KV Folding",
                "bib_path": "refs.bib"
            }),
        )
        .unwrap();
        let frame_v: Value = serde_json::from_str(&frame_out).unwrap();
        assert_eq!(frame_v["ok"], true);
        assert!(ws.join("paper/main.tex").is_file());

        // 2. Figure (compile_preview=false for fast unit test; live pdflatex tested separately)
        let (fig_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_figure",
            &json!({
                "out_path": "paper/figures/fig_overview.tex",
                "label": "fig:overview",
                "caption": "Paradigm contrast between hard eviction and SpecFold.",
                "compile_preview": false,
                "spec": {
                    "kind": "paradigm_contrast",
                    "prior_title": "(a) Hard Eviction",
                    "prior_steps": [{"title": "Stream", "role": "input"}, {"title": "Drop", "role": "failure"}],
                    "failure_callout": "Breaks Gram conservation",
                    "ours_title": "(b) SpecFold (Ours)",
                    "ours_steps": [{"title": "Stream", "role": "input"}, {"title": "Fold $\\mathbf{K}_e^\\top \\mathbf{V}_e$", "role": "invariant"}],
                    "invariant_callout": "Zero first-order bias"
                }
            }),
        )
        .unwrap();
        let fig_v: Value = serde_json::from_str(&fig_out).unwrap();
        assert_eq!(fig_v["ok"], true);
        assert!(fig_v["include_snippet"]
            .as_str()
            .unwrap()
            .contains("adjustbox"));

        // 3. Table
        let (tab_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_table",
            &json!({
                "out_path": "paper/tables/tab_main.tex",
                "compile_preview": false,
                "spec": {
                    "caption": "Main results on LongBench-v2 and RULER-128K.",
                    "label": "tab:main",
                    "wide": true,
                    "columns": [
                        {"name": "QA", "higher_is_better": true, "decimals": 1},
                        {"name": "Latency (ms)", "higher_is_better": false, "decimals": 1}
                    ],
                    "rows": [
                        {"method": "SnapKV", "citation": "li2024", "cells": [{"value": 63.4, "std": 1.5}, 21.4]},
                        {"method": "SpecFold (Ours)", "is_ours": true, "rule_before": true, "cells": [{"value": 82.1, "std": 0.8, "delta": 18.7}, 14.2]}
                    ]
                }
            }),
        )
        .unwrap();
        let tab_v: Value = serde_json::from_str(&tab_out).unwrap();
        assert_eq!(tab_v["ok"], true);

        // 4. Algorithm
        let (alg_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_algorithm",
            &json!({
                "out_path": "paper/sections/alg_fold.tex",
                "spec": {
                    "title": "SpecFold",
                    "label": "alg:fold",
                    "inputs": ["KV chunk $(\\mathbf{K}_e, \\mathbf{V}_e)$"],
                    "outputs": ["Folded basis $(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$"],
                    "steps": [{"kind": "stmt", "text": "Compute rank-$r$ SVD"}]
                }
            }),
        )
        .unwrap();
        let alg_v: Value = serde_json::from_str(&alg_out).unwrap();
        assert_eq!(
            alg_v["ok"], false,
            "unverified algorithm preview (no compile/audit run) must not report ok: {alg_v}"
        );

        // 5. Write grounded sections & audit
        std::fs::write(
            ws.join("paper/sections/experiments.tex"),
            "Table~\\ref{tab:main} shows SpecFold reaches 82.1\\% QA accuracy (+18.7 points over SnapKV \\citep{li2024}) at 14.2 ms latency because Gram folding preserves long-range retrieval.\n\\input{tables/tab_main.tex}\n",
        )
        .unwrap();
        let (audit_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({
                "project_dir": "paper",
                "source_files": ["experiment_results.md"],
                "required_arms": ["SnapKV", "SpecFold"]
            }),
        )
        .unwrap();
        let audit_v: Value = serde_json::from_str(&audit_out).unwrap();
        assert_eq!(audit_v["ready_for_submission"], true, "{audit_v}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn paper_studio_acl_frame_and_provenance_block_bib_pages_leakage() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-paper-acl-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("results.md"),
            "Our method achieves 82.1% accuracy on LongBench.",
        )
        .unwrap();
        // BibTeX contains volume=37 and pages=142--159 which MUST NOT source prose metrics!
        std::fs::write(
            ws.join("refs.bib"),
            "@inproceedings{li2024,\n  title={SnapKV},\n  author={Yuhong Li},\n  booktitle={NeurIPS},\n  volume={37},\n  pages={142--159},\n  year={2024}\n}\n",
        )
        .unwrap();

        let (frame_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_frame",
            &json!({
                "project_dir": "acl_paper",
                "venue": "ACL 2027",
                "title": "Exact Spectral Folding for Long-Context NLP",
                "bib_path": "refs.bib"
            }),
        )
        .unwrap();
        let frame_v: Value = serde_json::from_str(&frame_out).unwrap();
        assert_eq!(frame_v["ok"], true);
        let main_tex = std::fs::read_to_string(ws.join("acl_paper/main.tex")).unwrap();
        assert!(
            main_tex.contains("\\section*{Limitations}")
                && main_tex.contains("\\section*{Ethics Statement}"),
            "ACL frame must emit unnumbered Limitations and Ethics Statement: {main_tex}"
        );
        assert!(
            main_tex.find("\\label{tofu-pipeline-body-end}").unwrap()
                < main_tex.find("\\section*{Limitations}").unwrap(),
            "body-end marker must sit before exempt Limitations: {main_tex}"
        );

        // Write a section that fabricates 142% (present only in refs.bib `pages={142--159}`)
        std::fs::write(
            ws.join("acl_paper/sections/experiments.tex"),
            "In 2024, SnapKV \\citep{li2024} reached 82.1\\% while our fabricated gain was 142\\%.\n",
        )
        .unwrap();
        let (audit_out, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({
                "project_dir": "acl_paper",
                "source_files": ["results.md"]
            }),
        )
        .unwrap();
        let audit_v: Value = serde_json::from_str(&audit_out).unwrap();
        assert_eq!(audit_v["ready_for_submission"], false, "{audit_v}");
        let prov = format!("{}", audit_v["provenance_issues"]);
        assert!(
            prov.contains("142") && !prov.contains("2024") && !prov.contains("82.1"),
            "provenance must block .bib pages/volume (142) while allowing cited year (2024) and results (82.1): {audit_v}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn paper_audit_expands_input_sections_and_declared_bibliographies() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-paper-audit-inputs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paper = ws.join("paper");
        std::fs::create_dir_all(paper.join("sections")).unwrap();
        std::fs::create_dir_all(paper.join("refs")).unwrap();
        let acl_main = |body_inputs: &str, bib_inputs: &str| {
            format!(
                r"\documentclass[11pt]{{article}}
\usepackage[review]{{acl}}
\usepackage{{booktabs}}
\usepackage{{microtype}}
\usepackage{{inconsolata}}
\begin{{document}}
\section{{Method}}Method prose.
{body_inputs}
\bibliography{{references,extra}}
{bib_inputs}
\end{{document}}"
            )
        };
        std::fs::write(
            paper.join("main.tex"),
            acl_main("\\input{sections/body}\n\\input{sections/limitations}", ""),
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/body.tex"),
            "\\section{Conclusion}We compare against prior work \\citep{alpha2024,extra2025} and extend it.\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/limitations.tex"),
            "\\section*{Limitations}Our scope is bounded.\n\\section*{Ethics Statement}No human subjects.\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("references.bib"),
            "@inproceedings{alpha2024,\n  title={Alpha},\n  author={A. Author},\n  year={2024}\n}\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("extra.bib"),
            "@article{extra2025,\n  title={Extra},\n  author={B. Author},\n  year={2025}\n}\n",
        )
        .unwrap();

        let (raw, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ACL 2027"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        let errors = v["errors"].to_string();
        assert!(
            !errors.contains("venue.acl-limitations") && !errors.contains("cited keys missing"),
            "ACL input-tree + references/extra bibliography must have no false positives: {v}"
        );
        assert_eq!(v["ready_for_submission"], true, "{v}");

        // \addbibresource with explicit .bib extensions also resolves both files.
        let adb_main = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\addbibresource{refs/a.bib}
\addbibresource{refs/b.bib}
\begin{document}
\section{Method}Method prose \citep{a2020,b2021}.
\input{sections/body}
\input{sections/limitations}
\printbibliography
\end{document}";
        std::fs::write(paper.join("main.tex"), adb_main).unwrap();
        std::fs::write(
            paper.join("sections/body.tex"),
            "\\section{Conclusion}We build on \\citep{a2020,b2021}.\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("refs/a.bib"),
            "@inproceedings{a2020,\n  title={A},\n  author={A. Author},\n  year={2020}\n}\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("refs/b.bib"),
            "@article{b2021,\n  title={B},\n  author={B. Author},\n  year={2021}\n}\n",
        )
        .unwrap();
        let (raw, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ACL 2027"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ready_for_submission"], true, "{v}");
        assert_eq!(v["bib_entry_count"], 2, "{v}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn paper_audit_still_catches_missing_citations_and_misplaced_limitations() {
        let ws = std::env::temp_dir().join(format!(
            "tofu-paper-audit-neg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paper = ws.join("paper");
        std::fs::create_dir_all(paper.join("sections")).unwrap();
        let write_main = |tail: &str| {
            std::fs::write(
                paper.join("main.tex"),
                format!(
                    r"\documentclass[11pt]{{article}}
\usepackage[review]{{acl}}
\usepackage{{booktabs}}
\usepackage{{microtype}}
\usepackage{{inconsolata}}
\begin{{document}}
\section{{Method}}Method prose.
\input{{sections/body}}
\input{{sections/limitations}}
{tail}
\end{{document}}"
                ),
            )
            .unwrap();
        };
        std::fs::write(
            paper.join("sections/body.tex"),
            "\\section{Conclusion}Prior work \\citep{alpha2024} and \\citep{ghost2025}.\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/limitations.tex"),
            "\\section*{Limitations}Scope.\n\\section*{Ethics Statement}None.\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("references.bib"),
            "@inproceedings{alpha2024,\n  title={Alpha},\n  author={A. Author},\n  year={2024}\n}\n",
        )
        .unwrap();

        write_main("\\bibliography{references}");
        let (raw, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ACL 2027"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        let errors = v["errors"].to_string();
        assert!(
            errors.contains("ghost2025") && errors.contains("cited keys missing"),
            "real missing citation must still error: {v}"
        );
        assert!(
            !errors.contains("venue.acl-limitations"),
            "valid Limitations position must not be flagged: {v}"
        );
        assert_eq!(v["ready_for_submission"], false, "{v}");

        // Limitations moved after the bibliography must be flagged.
        std::fs::write(
            paper.join("main.tex"),
            r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Method}Method prose.
\input{sections/body}
\bibliography{references}
\input{sections/limitations}
\end{document}",
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/body.tex"),
            "\\section{Conclusion}Prior work \\citep{alpha2024}.\n",
        )
        .unwrap();
        let (raw, _) = run_paper_studio_tool(
            &ws,
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ACL 2027"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        let errors = v["errors"].to_string();
        assert!(
            errors.contains("venue.acl-limitations")
                && errors
                    .contains("Limitations section must appear BEFORE References/Bibliography"),
            "misplaced Limitations must still error: {v}"
        );
        assert_eq!(v["ready_for_submission"], false, "{v}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn copy_project_for_build_skips_outside_symlinks_and_directory_cycles() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "TOP_SECRET").unwrap();

        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("main.tex"), "hello").unwrap();
        symlink(&secret, src.path().join("leak.tex")).unwrap();

        let dst1 = tempfile::tempdir().unwrap();
        copy_project_for_build(src.path(), dst1.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst1.path().join("main.tex")).unwrap(),
            "hello"
        );
        assert!(
            !dst1.path().join("leak.tex").exists(),
            "symlink to outside file must not be copied"
        );

        // Now add a directory symlink cycle pointing back to `src`.
        symlink(src.path(), src.path().join("loop_dir")).unwrap();
        let dst2 = tempfile::tempdir().unwrap();
        copy_project_for_build(src.path(), dst2.path()).unwrap();
        assert!(!dst2.path().join("loop_dir").exists());

        // Non-regular entries (FIFOs) are skipped without blocking.
        let fifo = src.path().join("pipe.tex");
        if Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            let dst_fifo = tempfile::tempdir().unwrap();
            copy_project_for_build(src.path(), dst_fifo.path()).unwrap();
            assert!(!dst_fifo.path().join("pipe.tex").exists());
        }

        // Pre-existing symlink at destination file or root is refused instead of overwritten.
        let dst_link_file = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.tex");
        std::fs::write(&victim, "UNTOUCHED").unwrap();
        symlink(&victim, dst_link_file.path().join("main.tex")).unwrap();
        assert!(copy_project_for_build(src.path(), dst_link_file.path()).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "UNTOUCHED");

        let dst_link_root = outside.path().join("dst_link");
        let real_dst = tempfile::tempdir().unwrap();
        symlink(real_dst.path(), &dst_link_root).unwrap();
        assert!(copy_project_for_build(src.path(), &dst_link_root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_main_file_rejects_traversal_flags_empty_and_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside.tex");
        std::fs::write(&outside, "outside").unwrap();

        let project = root.path().join("paper");
        std::fs::create_dir_all(project.join("sections")).unwrap();
        std::fs::write(project.join("main.tex"), "ok").unwrap();
        std::fs::write(project.join("sections/paper.tex"), "ok").unwrap();
        std::fs::write(project.join("-shell-escape"), "flag").unwrap();
        std::fs::write(project.join("--foo"), "flag").unwrap();
        symlink(&outside, project.join("escape_link.tex")).unwrap();
        symlink(project.join("main.tex"), project.join("local_link.tex")).unwrap();
        symlink(project.join("sections"), project.join("dir_link")).unwrap();
        std::fs::write(project.join("sections/-flag.tex"), "flag").unwrap();

        for bad in [
            "../outside.tex",
            "/etc/passwd",
            "-shell-escape",
            "--foo",
            "",
            "escape_link.tex",
            "local_link.tex",
            "dir_link/paper.tex",
            "sections/-flag.tex",
            "./main.tex",
            "main.tex/",
            "\\input.tex",
            "&fmt.tex",
            "main.tex\0",
        ] {
            assert!(
                validate_main_file(&project, bad).is_err(),
                "expected main_file {bad:?} to be rejected"
            );
        }

        assert!(validate_main_file(&project, "main.tex").is_ok());
        assert!(validate_main_file(&project, "sections/paper.tex").is_ok());
        assert!(
            run_paper_compile(
                root.path(),
                1,
                &json!({"project_dir": "paper", "main_file": ""})
            )
            .is_err(),
            "explicit empty main_file must be rejected instead of falling back to main.tex"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_pdflatex_cmd_applies_tex_sandbox_env_and_flag() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("invoked.txt");
        let fake = dir.path().join("fake-pdflatex");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\" > \"{}\"\nprintf 'ENV:openin=%s openout=%s shell=%s out=%s\\n' \"$openin_any\" \"$openout_any\" \"$shell_escape\" \"$TEXMFOUTPUT\" >> \"{}\"\n",
                record.display(),
                record.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (ok, _) = run_pdflatex_cmd(dir.path(), "main.tex", fake.to_str().unwrap(), 1);
        assert!(ok);
        let logged = std::fs::read_to_string(&record).unwrap();
        assert!(logged.contains("-no-shell-escape"), "{logged}");
        assert!(logged.contains("-- ./main.tex"), "{logged}");
        assert!(
            logged.contains(&format!(
                "ENV:openin=p openout=p shell=f out={}",
                dir.path().display()
            )),
            "{logged}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_subprocess_closes_stdin_caps_stdout_and_kills_on_timeout() {
        use std::time::Instant;

        // Even when the caller attached a live pipe writer, stdin must be forced to Stdio::null()
        // so a subprocess reading stdin hits EOF immediately instead of hanging until timeout.
        let (reader, _writer) = std::io::pipe().unwrap();
        let mut cat = Command::new("/bin/cat");
        cat.stdin(Stdio::from(reader));
        let cat_out = run_bounded_subprocess(
            &mut cat,
            Duration::from_millis(200),
            1024,
            "test_bounded_stdin_null",
        )
        .expect("run_bounded_subprocess must close stdin to Stdio::null()");
        assert!(cat_out.status.success());
        assert!(cat_out.stdout.is_empty());
        assert!(!cat_out.stdout_truncated);

        // Oversized stdout is capped at max_stream_bytes and flagged truncated.
        let cap = 128usize;
        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=4 2>/dev/null | tr '\\0' 'x'",
        ]);
        let chatty_out = run_bounded_subprocess(
            &mut chatty,
            Duration::from_secs(5),
            cap,
            "test_bounded_stdout_cap",
        )
        .expect("chatty subprocess must complete");
        assert!(chatty_out.status.success());
        assert_eq!(chatty_out.stdout.len(), cap);
        assert!(chatty_out.stdout_truncated);

        // Hung subprocess is killed promptly when the timeout elapses.
        let mut slow = Command::new("/bin/sleep");
        slow.arg("2");
        let start = Instant::now();
        let err = run_bounded_subprocess(
            &mut slow,
            Duration::from_millis(100),
            1024,
            "test_bounded_timeout",
        )
        .expect_err("hung subprocess must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "hung subprocess was not terminated promptly: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn paper_figure_render_svg_inlines_local_png_and_records_audit_receipt() {
        let root = tempfile::tempdir().unwrap();
        let plate_path = root.path().join("paper/figs/plates/demo_plate.png");
        std::fs::create_dir_all(plate_path.parent().unwrap()).unwrap();
        // Valid 1x1 RGBA PNG (Okabe-Ito blue pixel).
        const ONE_BY_ONE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x60, 0x98, 0xE2, 0xF8, 0x0F, 0x00, 0x02, 0x26, 0x01, 0x25, 0x48, 0x14,
            0x71, 0x24, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&plate_path, ONE_BY_ONE_PNG).unwrap();

        std::fs::write(root.path().join("paper/main.tex"), "").unwrap();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="420" height="220" viewBox="0 0 420 220">
          <image href="demo_plate.png" x="20" y="30" width="160" height="120"/>
          <text x="210" y="75" font-family="DejaVu Sans, Helvetica, Arial, sans-serif" font-size="14" fill="#1F2937">Causal Rounding Gate</text>
          <text x="210" y="105" font-family="DejaVu Sans, Helvetica, Arial, sans-serif" font-size="11" fill="#0072B2">Zero Drift Under BF16</text>
        </svg>"##;

        let res = run_paper_figure(
            root.path(),
            &json!({
                "action": "render_svg",
                "svg": svg,
                "out_path": "paper/figs/hybrid_svg.pdf",
                "asset_paths": {"demo_plate.png": "paper/figs/plates/demo_plate.png"},
                "export_pptx": true,
                "width_mm": 140.0,
                "height_mm": 74.0
            }),
        );
        // Only assert full render if chrome-headless-shell/rsvg-convert is available on this host.
        if let Ok((out_json, _img)) = res {
            let v: Value = serde_json::from_str(&out_json).unwrap();
            assert_eq!(v["ok"], true, "render_svg returned non-ok: {v:#}");
            assert!(root.path().join("paper/figs/hybrid_svg.pdf").is_file());
            assert_eq!(v["figure_audit_receipt"]["t2i_assisted"], false);
            assert_eq!(
                v["pptx_export"]["element_counts"]["raster_images"], 1,
                "{v:#}"
            );
            let receipt_path = root.path().join("paper/.tofu/figure_audits.json");
            assert!(
                receipt_path.is_file(),
                "render_svg must emit SHA-256 audit receipt when mutool succeeds"
            );

            // Inspecting the generated PDF should also succeed and keep the verified receipt fresh.
            let (inspect_json, _) = run_paper_figure(
                root.path(),
                &json!({
                    "action": "inspect",
                    "path": "paper/figs/hybrid_svg.pdf",
                    "role": "method_diagram",
                    "printed_width_cm": 14.0
                }),
            )
            .expect("inspect should succeed on compiled vector PDF");
            let iv: Value = serde_json::from_str(&inspect_json).unwrap();
            assert_eq!(iv["ok"], true, "inspect returned non-ok: {iv:#}");
            assert_eq!(iv["action"], "inspect");
            assert_eq!(iv["figure_audit_receipt"]["t2i_assisted"], false);
            assert_eq!(iv["detected_raster_clipart"], false);
        }
    }

    #[test]
    fn extract_bbox_text_metrics_measures_per_block_prose_and_skips_numeric_ticks() {
        let chart_xml = r#"<doc><page width="476.0" height="198.0">
          <flow>
            <block xMin="10" yMin="2" xMax="180" yMax="11">
              <line xMin="10" yMin="2" xMax="180" yMax="11">
                <word xMin="10" yMin="2" xMax="25" yMax="11">(a)</word>
                <word xMin="28" yMin="2" xMax="95" yMax="11">Primary</word>
                <word xMin="98" yMin="2" xMax="150" yMax="11">Accuracy</word>
              </line>
            </block>
            <block xMin="5" yMin="20" xMax="25" yMax="140">
              <line xMin="5" yMin="20" xMax="25" yMax="29"><word xMin="5" yMin="20" xMax="25" yMax="29">0.0</word></line>
              <line xMin="5" yMin="50" xMax="25" yMax="59"><word xMin="5" yMin="50" xMax="25" yMax="59">0.25</word></line>
              <line xMin="5" yMin="80" xMax="25" yMax="89"><word xMin="5" yMin="80" xMax="25" yMax="89">0.50</word></line>
              <line xMin="5" yMin="110" xMax="25" yMax="119"><word xMin="5" yMin="110" xMax="25" yMax="119">100%</word></line>
            </block>
            <block xMin="300" yMin="20" xMax="420" yMax="60">
              <line xMin="300" yMin="20" xMax="400" yMax="29"><word xMin="300" yMin="20" xMax="360" yMax="29">Ours</word><word xMin="365" yMin="20" xMax="400" yMax="29">(CF)</word></line>
              <line xMin="300" yMin="35" xMax="400" yMax="44"><word xMin="300" yMin="35" xMax="370" yMax="44">Baseline</word></line>
            </block>
          </flow>
        </page></doc>"#;
        let (labels, prose_chars, p10_pt) = extract_bbox_text_metrics(chart_xml);
        assert_eq!(
            labels,
            vec!["(a) Primary Accuracy", "Ours (CF)", "Baseline"]
        );
        assert!(
            prose_chars <= 25,
            "expected max single-block prose <= 25, got {prose_chars}"
        );
        assert_eq!(p10_pt, Some(9.0));

        let prose_wall_xml = r#"<doc><page width="400.0" height="200.0">
          <flow>
            <block xMin="10" yMin="10" xMax="390" yMax="100">
              <line xMin="10" yMin="10" xMax="390" yMax="20"><word xMin="10" yMin="10" xMax="390" yMax="20">This paragraph explains the entire methodology in verbose prose inside a figure box rather than using crisp schematic callouts.</word></line>
              <line xMin="10" yMin="25" xMax="390" yMax="35"><word xMin="10" yMin="25" xMax="390" yMax="35">And it keeps going for another full sentence to trigger the large prose block gate.</word></line>
            </block>
          </flow>
        </page></doc>"#;
        let (_, wall_chars, _) = extract_bbox_text_metrics(prose_wall_xml);
        assert!(
            wall_chars > 160,
            "expected real prose wall > 160 chars, got {wall_chars}"
        );

        // Regression test 1: vertical column of short axis tick labels must NOT trigger large_prose_block.
        let axis_ticks_xml = r#"<doc><page width="400.0" height="200.0">
          <flow>
            <block xMin="10" yMin="10" xMax="140" yMax="180">
              <line xMin="10" yMin="10" xMax="120" yMax="19"><word xMin="10" yMin="10" xMax="70" yMax="19">Foata-Hybrid</word><word xMin="74" yMin="10" xMax="120" yMax="19">(Ours)</word></line>
              <line xMin="10" yMin="25" xMax="120" yMax="34"><word xMin="10" yMin="25" xMax="60" yMax="34">Serial</word><word xMin="64" yMin="25" xMax="120" yMax="34">(Reactive)</word></line>
              <line xMin="10" yMin="40" xMax="135" yMax="49"><word xMin="10" yMin="40" xMax="90" yMax="49">Flash-Searcher</word><word xMin="94" yMin="40" xMax="135" yMax="49">(ICLR'26)</word></line>
              <line xMin="10" yMin="55" xMax="120" yMax="64"><word xMin="10" yMin="55" xMax="60" yMax="64">Naive</word><word xMin="64" yMin="55" xMax="120" yMax="64">Parallel</word></line>
              <line xMin="10" yMin="70" xMax="120" yMax="79"><word xMin="10" yMin="70" xMax="50" yMax="79">DTA</word><word xMin="54" yMin="70" xMax="120" yMax="79">(ACL'25)</word></line>
              <line xMin="10" yMin="85" xMax="130" yMax="94"><word xMin="10" yMin="85" xMax="130" yMax="94">LLMCompiler+Joiner</word></line>
              <line xMin="10" yMin="100" xMax="130" yMax="109"><word xMin="10" yMin="100" xMax="130" yMax="109">LLMCompiler+Retry</word></line>
              <line xMin="10" yMin="115" xMax="130" yMax="124"><word xMin="10" yMin="115" xMax="130" yMax="124">Foata-CascAlloc</word></line>
              <line xMin="10" yMin="130" xMax="130" yMax="139"><word xMin="10" yMin="130" xMax="130" yMax="139">Foata-Downstream</word></line>
            </block>
          </flow>
        </page></doc>"#;
        let (_, axis_prose, _) = extract_bbox_text_metrics(axis_ticks_xml);
        assert!(
            axis_prose <= 28,
            "stacked axis tick labels should not be summed as prose wall, got {axis_prose}"
        );

        // Regression test 2: math subscripts like `\hat{\beta}_{\mathrm{emp}}` on a 9pt line
        // must not drag p10 font size below the 7pt house floor.
        let math_sub_xml = r#"<doc><page width="400.0" height="200.0">
          <flow>
            <block xMin="10" yMin="10" xMax="200" yMax="40">
              <line xMin="10" yMin="10" xMax="180" yMax="19">
                <word xMin="10" yMin="10" xMax="55" yMax="19">Cascading</word>
                <word xMin="58" yMin="10" xMax="88" yMax="19">Ratio</word>
                <word xMin="92" yMin="10" xMax="99" yMax="19">β</word>
                <word xMin="93" yMin="10" xMax="97" yMax="13">ˆ</word>
                <word xMin="99" yMin="14" xMax="115" yMax="20.4">emp</word>
              </line>
            </block>
          </flow>
        </page></doc>"#;
        let (_, _, math_p10) = extract_bbox_text_metrics(math_sub_xml);
        assert_eq!(
            math_p10,
            Some(9.0),
            "math subscript/accent should not drag p10 below 9.0pt"
        );
    }

    #[test]
    fn resolve_compile_project_and_main_supports_tex_path_alias() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("paper/acl2027");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("main.tex"), "\\documentclass{article}").unwrap();
        let (dir, mf) = resolve_compile_project_and_main(
            root.path(),
            &json!({"tex_path": "paper/acl2027/main.tex", "venue": "acl"}),
        )
        .expect("tex_path should resolve cleanly");
        assert_eq!(dir, sub);
        assert_eq!(mf.as_deref(), Some("main.tex"));
    }

    #[test]
    fn parse_pdfimages_list_detects_embedded_clipart_vs_pure_vector() {
        let clipart = "\
page   num  type   width height color comp bpc  enc interp  object ID x-ppi y-ppi size ratio\n\
--------------------------------------------------------------------------------------------\n\
   1     0 image     400   213  rgb     3   8  image  no        13  0   100   100 75.3K  30%\n";
        let (count, max_px, frac) =
            parse_pdfimages_list_coverage(clipart, Some(480.0), Some(240.0));
        assert_eq!(count, 1);
        assert_eq!(max_px, 85_200);
        assert!(frac > 0.30, "expected raster fraction > 0.30, got {frac}");

        let pure_vector = "\
page   num  type   width height color comp bpc  enc interp  object ID x-ppi y-ppi size ratio\n\
--------------------------------------------------------------------------------------------\n";
        let (v_count, v_px, v_frac) =
            parse_pdfimages_list_coverage(pure_vector, Some(480.0), Some(240.0));
        assert_eq!((v_count, v_px, v_frac), (0, 0, 0.0));
    }

    #[test]
    fn paper_figure_list_icons_and_compose_diagram_produce_zero_raster_vector_pdf() {
        let root = tempfile::tempdir().unwrap();

        let (list_json, _) = run_paper_figure(
            root.path(),
            &json!({"action": "list_icons", "query": "gate"}),
        )
        .expect("list_icons should succeed");
        let lv: Value = serde_json::from_str(&list_json).unwrap();
        assert_eq!(lv["ok"], true);
        assert!(lv["total_catalog_icons"].as_u64().unwrap_or(0) >= 40);
        assert!(lv["matched_count"].as_u64().unwrap_or(0) >= 2);

        let compose_res = run_paper_figure(
            root.path(),
            &json!({
                "action": "compose_diagram",
                "out_path": "paper/figs/fig1_hero_composed.pdf",
                "role": "concept_hero",
                "label": "fig:hero",
                "attach_preview": false,
                "spec": {
                    "width_mm": 165.0,
                    "height_mm": 74.0,
                    "panels": [
                        {
                            "tag": "(a)",
                            "title": "Unconstrained Baseline",
                            "tone": "crimson",
                            "icon": "warn",
                            "width_weight": 1.0,
                            "blocks": [
                                {
                                    "kind": "icon_card",
                                    "title": "Mutable Judge",
                                    "icon": "unlock",
                                    "badge": "Drift",
                                    "tone": "crimson",
                                    "body": "Shared gradient causes bias"
                                }
                            ]
                        },
                        {
                            "tag": "(b)",
                            "title": "Frozen Counterfactual Gate",
                            "tone": "teal",
                            "icon": "shield_check",
                            "width_weight": 1.3,
                            "blocks": [
                                {
                                    "kind": "flow_chain",
                                    "title": "Causal Attribution",
                                    "badge": "Zero Drift",
                                    "tone": "teal",
                                    "nodes": [
                                        {"title": "Rollout", "subtitle": "T steps", "icon": "agent", "tone": "cobalt"},
                                        {"title": "Frozen Judge", "subtitle": "stop-grad", "icon": "lock", "tone": "teal"}
                                    ],
                                    "edge_labels": ["ΔR"]
                                }
                            ]
                        },
                        {
                            "tag": "(c)",
                            "title": "Headline Gain",
                            "tone": "neutral",
                            "icon": "bar_chart",
                            "width_weight": 0.9,
                            "blocks": [
                                {
                                    "kind": "mini_bars",
                                    "groups": [{
                                        "title": "Held-Out EM",
                                        "delta": "+18 pts",
                                        "bars": [
                                            {"fraction": 0.35, "value_label": "42.0%", "color": "#CBD5E1"},
                                            {"fraction": 0.62, "value_label": "60.0%", "color": "#0F766E", "bold": true}
                                        ]
                                    }]
                                }
                            ]
                        }
                    ]
                }
            }),
        );
        if let Ok((out_json, _)) = compose_res {
            let v: Value = serde_json::from_str(&out_json).unwrap();
            assert_eq!(v["ok"], true, "compose_diagram failed: {v:#}");
            assert_eq!(
                v["embedded_raster_count"], 0,
                "composed hero must have 0 rasters"
            );
            assert_eq!(v["figure_audit_receipt"]["t2i_assisted"], false);
            assert!(root
                .path()
                .join("paper/figs/fig1_hero_composed.pdf")
                .is_file());
        }
    }

    #[test]
    fn paper_figure_exemplar_recipes_and_compose_figure_work_end_to_end() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("paper/figs")).unwrap();
        std::fs::write(
            root.path().join("paper/main.tex"),
            "\\documentclass{article}\n\\begin{document}hello\\end{document}\n",
        )
        .unwrap();

        let (recipes_raw, _) =
            run_paper_figure(root.path(), &json!({"action": "exemplar_recipes"}))
                .expect("exemplar_recipes should succeed");
        let recipes_v: Value = serde_json::from_str(&recipes_raw).unwrap();
        assert_eq!(recipes_v["ok"], true);
        assert_eq!(recipes_v["categories"].as_array().map_or(0, Vec::len), 4);

        let compose_res = run_paper_figure(
            root.path(),
            &json!({
                "action": "compose_figure",
                "out_path": "paper/figs/fig_mech.pdf",
                "label": "fig:mech",
                "spec": {
                    "width_mm": 165.0,
                    "height_mm": 64.0,
                    "theme": "editorial",
                    "layout": "row",
                    "panels": [
                        {
                            "tag": "(a)",
                            "title": "Calibrated objective",
                            "kind": "equation_contrast",
                            "items": [
                                {
                                    "name": "Naive",
                                    "latex": "s(q,d) > \\tau",
                                    "is_ours": false
                                },
                                {
                                    "name": "Claim-Verified (Ours)",
                                    "latex": "\\min_{c} P(c \\mid d^\\star) \\ge 1 - \\alpha",
                                    "is_ours": true
                                }
                            ]
                        }
                    ]
                }
            }),
        );
        if let Ok((out_json, _)) = compose_res {
            let v: Value = serde_json::from_str(&out_json).unwrap();
            assert_eq!(v["ok"], true, "compose_figure failed: {v:#}");
            assert_eq!(v["embedded_raster_count"], 0);
            assert!(root.path().join("paper/figs/fig_mech.pdf").is_file());
        }
    }

    #[test]
    fn paper_audit_blocks_inline_crammed_tables_report_abstract_spacing_hacks_and_unaudited_figures(
    ) {
        let root = tempfile::tempdir().unwrap();
        let paper = root.path().join("paper");
        std::fs::create_dir_all(paper.join("sections")).unwrap();
        std::fs::create_dir_all(paper.join("figs")).unwrap();
        std::fs::write(paper.join("figs/unverified.pdf"), b"%PDF-1.4\n").unwrap();
        std::fs::write(
            paper.join("refs.bib"),
            "@inproceedings{a2024,\n  title={Alpha},\n  author={A. Author},\n  year={2024}\n}\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("main.tex"),
            r"\documentclass{article}
\usepackage{booktabs}
\setlength{\textfloatsep}{4pt}
\begin{document}
\begin{abstract}
\textbf{Finding 1:} \textbf{Finding 2:} \textbf{Finding 3:} Using \texttt{sparse\_addr\_v2}, \texttt{claim\_gate}, \texttt{hash\_bucket\_k}, and \texttt{verify\_span} across 15.2\%, 24.8\%, 31.4\%, 44.1\%, 58.9\%, 62.3\%, 71.0\%, 83.4\%, 91.2\%, 94.5\%, 97.1\%, 98.4\%, and 99.1\% ($p < 0.001$) yields strong improvements.
\end{abstract}
\input{sections/experiments}
\bibliography{refs}
\end{document}",
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/experiments.tex"),
            r"\section{Experiments}
We evaluate against \citep{a2024} in Figure~\ref{fig:unv} and Table~\ref{tab:cram}.
\begin{figure*}[t]
\centering
\includegraphics[width=0.68\textwidth]{figs/unverified.pdf}
\caption{Squeezed unverified figure.}
\label{fig:unv}
\end{figure*}
\begin{table*}[t]
\centering
\scriptsize
\renewcommand{\arraystretch}{0.76}
\begin{tabular}{lcc}
\toprule
Method & Hit/F1 & Mem/Lat \\
\midrule
BM25 / Dense & 0.42/0.51 & 128/4.2 \\
Ours / Abl & 0.91/0.88 & 512/1.8 \\
\bottomrule
\end{tabular}
\caption{Crammed inline table.}
\label{tab:cram}
\end{table*}",
        )
        .unwrap();

        let (raw, _) = run_paper_studio_tool(
            root.path(),
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ICML 2026"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ready_for_submission"], false, "{v:#}");
        let errs = v["errors"].to_string();
        assert!(errs.contains("craft.abstract_code_clutter"), "{errs}");
        assert!(errs.contains("craft.abstract_bold_spam"), "{errs}");
        assert!(errs.contains("craft.abstract_pvalues"), "{errs}");
        assert!(errs.contains("craft.abstract_numeric_dump"), "{errs}");
        assert!(errs.contains("craft.spacing_cram_hack"), "{errs}");
        assert!(errs.contains("craft.squeezed_wide_figure"), "{errs}");
        assert!(
            errs.contains("figure.unverified_manuscript_figure"),
            "{errs}"
        );
        assert!(errs.contains("table_microscopic_cramming"), "{errs}");
        assert!(errs.contains("table_slash_cramming"), "{errs}");
    }

    #[test]
    fn paper_audit_hard_blocks_superseded_legacy_backbones_and_legacy_only_benchmarks() {
        let root = tempfile::tempdir().unwrap();
        let paper = root.path().join("paper");
        std::fs::create_dir_all(paper.join("sections")).unwrap();
        std::fs::write(
            paper.join("refs.bib"),
            "@inproceedings{kim2024,title={LLMCompiler},author={Kim, S.},booktitle={ICML},year={2024}}\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("main.tex"),
            r"\documentclass{article}
\begin{document}
\title{Stale Experiment Check}
\begin{abstract}
We evaluate Qwen2.5-7B-Instruct, Meta-Llama-3.1-8B-Instruct, and Gemma-2-9B-IT on HotpotQA and MuSiQue against LLMCompiler.
\end{abstract}
\input{sections/experiments}
\bibliography{refs}
\end{document}",
        )
        .unwrap();
        std::fs::write(
            paper.join("sections/experiments.tex"),
            r"\section{Experiments}
We run Qwen2.5-7B-Instruct, Meta-Llama-3.1-8B-Instruct, and Gemma-2-9B-IT on HotpotQA and MuSiQue against \citep{kim2024}.
\section*{Limitations}
Testing Qwen3.5-9B, Gemma-4-E4B-it, and ToolHop is deferred to future work.",
        )
        .unwrap();

        let (raw, _) = run_paper_studio_tool(
            root.path(),
            1,
            "paper_audit",
            &json!({"project_dir": "paper", "venue": "ACL 2027"}),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["ready_for_submission"], false, "{v:#}");
        let errs = v["errors"].to_string();
        assert!(
            errs.contains("pre_writing.superseded_main_backbones"),
            "expected superseded_main_backbones hard block: {errs}"
        );
        assert!(
            errs.contains("pre_writing.legacy_only_benchmarks"),
            "expected legacy_only_benchmarks hard block: {errs}"
        );
    }

    #[test]
    fn paper_switch_venue_end_to_end_chain_plan_rollback_and_real_pdflatex_compile() {
        let root = tempfile::Builder::new()
            .prefix("tofu-paper-switch-e2e-")
            .tempdir()
            .unwrap();
        let ws = root.path();
        let paper = ws.join("paper");
        std::fs::create_dir_all(paper.join("sections")).unwrap();
        std::fs::create_dir_all(paper.join("tables")).unwrap();
        std::fs::write(
            paper.join("refs.bib"),
            "@inproceedings{li2024,\n  title={SnapKV: LLM Knows What You are Looking for Before Generation},\n  author={Yuhong Li and others},\n  booktitle={NeurIPS},\n  year={2024}\n}\n",
        )
        .unwrap();
        // Put a stale prior-venue .sty file to prove pruning + rollback restores it cleanly.
        std::fs::write(
            paper.join("iclr2027_conference.sty"),
            "% dummy prior iclr style\n",
        )
        .unwrap();
        std::fs::write(
            paper.join("tables/tab_main.tex"),
            r"\begin{table}[t]
\centering
\begin{tabular}{lccccc}
\toprule
Method & M1 & M2 & M3 & M4 & Avg \\
\midrule
SnapKV \citep{li2024} & 63.4 & 64.0 & 62.8 & 63.1 & 63.3 \\
Ours & 82.1 & 81.9 & 82.5 & 82.0 & 82.1 \\
\bottomrule
\end{tabular}
\caption{Benchmark comparison.}
\label{tab:main}
\end{table}
",
        )
        .unwrap();

        let original_iclr_main = r#"\documentclass{article}
\usepackage{iclr2027_conference,times}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{booktabs}
\usepackage{bm}
\usepackage{wrapfig}
\DeclareMathOperator{\SpecFold}{SpecFold}
\newcommand{\myMethod}{\textsc{SpecFold}}
\title{Spectral Folding for Long-Context Attention}
\author{Alice Zhang \and Bob Lee}
\begin{document}
\maketitle
\begin{abstract}
We introduce \myMethod{}, a spectral folding mechanism that preserves retrieval quality under tight KV cache budgets.
\end{abstract}
\section{Introduction}
Long-context transformers face KV bottlenecks \citep{li2024}. All experiments run with learning rate 1e-4, batch size 32, and 3 random seeds on A100 GPUs.
\section{Method}
We project evicted keys using $\SpecFold(\bm{K}, \bm{V})$ with bounded spectral error.
\section{Experiments}
Table~\ref{tab:main} compares methods.
\input{tables/tab_main.tex}
\section{Limitations}
Our analysis assumes approximate low-rank tail spectrum on long-context keys.
\section{Conclusion}
\myMethod{} preserves retrieval accuracy across long-context tasks.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{AI use statement}
An LLM assisted with grammar editing only; all proofs and experiments were verified by authors.
\bibliographystyle{iclr2027_conference}
\bibliography{refs}
\appendix
\section{Proof of Theorem 1}
Detailed spectral perturbation bound.
\end{document}
"#;
        std::fs::write(paper.join("main.tex"), original_iclr_main).unwrap();

        // 0. list_venues enumerates pinned catalog
        let (list_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({"action": "list_venues"}),
        )
        .unwrap();
        let list_v: Value = serde_json::from_str(&list_raw).unwrap();
        assert_eq!(list_v["ok"], true);
        assert!(list_v["pinned_editions"].as_u64().unwrap_or(0) >= 10);

        // 1. Dry-run plan (ICLR -> ACL 2027) must NOT mutate disk!
        let (plan_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({
                "action": "plan",
                "project_dir": "paper",
                "target_venue": "ACL 2027",
                "fetch_official_kit": false
            }),
        )
        .unwrap();
        let plan_v: Value = serde_json::from_str(&plan_raw).unwrap();
        assert_eq!(plan_v["ok"], true);
        assert_eq!(plan_v["dry_run"], true);
        assert_eq!(plan_v["source_family"], "iclr");
        assert_eq!(plan_v["target_profile"]["family"], "acl");
        assert_eq!(plan_v["geometry_delta"]["column_layout_changed"], true);
        assert!(plan_v["stale_venue_files_to_archive"]
            .to_string()
            .contains("iclr2027_conference.sty"));
        assert_eq!(
            std::fs::read_to_string(paper.join("main.tex")).unwrap(),
            original_iclr_main,
            "dry-run plan must not touch main.tex"
        );

        // 2. Unverified future year refuses without draft_on!
        let refused = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({
                "project_dir": "paper",
                "target_venue": "NeurIPS 2027",
                "fetch_official_kit": false
            }),
        );
        assert!(
            refused.is_err(),
            "unverified future year without draft_on must refuse"
        );

        // 3. Switch ICLR -> ACL 2027 (offline fallback, fetch_official_kit=false)
        let (sw1_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({
                "project_dir": "paper",
                "target_venue": "ACL 2027",
                "fetch_official_kit": false
            }),
        )
        .unwrap();
        let sw1: Value = serde_json::from_str(&sw1_raw).unwrap();
        assert_eq!(sw1["ok"], true, "{sw1:#}");
        assert_eq!(sw1["post_switch_syntax_errors"], json!([]));
        assert_eq!(
            sw1["post_switch_venue_conformance"]["passed"], true,
            "{sw1:#}"
        );
        // Old iclr2027_conference.sty pruned out of project_dir (backed up safely)
        assert!(!paper.join("iclr2027_conference.sty").exists());
        // Included wide table promoted to table*
        let tab_after_acl = std::fs::read_to_string(paper.join("tables/tab_main.tex")).unwrap();
        assert!(
            tab_after_acl.contains("\\begin{table*}[t]"),
            "{tab_after_acl}"
        );
        let mig1_id = sw1["migration_id"].as_str().unwrap().to_string();

        // Verify real pdflatex compilation on migrated ACL 2027 paper when pdflatex is installed!
        let has_pdflatex = Command::new("pdflatex")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if has_pdflatex {
            let (c1_raw, _) = run_paper_studio_tool(
                ws,
                1,
                "paper_compile",
                &json!({"project_dir": "paper", "attach_sheet": false}),
            )
            .unwrap();
            let c1: Value = serde_json::from_str(&c1_raw).unwrap();
            assert_eq!(c1["ok"], true, "migrated ACL paper failed pdflatex: {c1:#}");
            assert!(c1["total_pages"].as_u64().unwrap_or(0) >= 1, "{c1:#}");
        }

        // 4. Chain switch: ACL 2027 -> AAAI 2027 (strips wrapfig/hyperref, splits appendix to supplementary.tex!)
        let (sw2_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({
                "project_dir": "paper",
                "target_venue": "AAAI 2027",
                "fetch_official_kit": false
            }),
        )
        .unwrap();
        let sw2: Value = serde_json::from_str(&sw2_raw).unwrap();
        assert_eq!(sw2["ok"], true, "{sw2:#}");
        assert_eq!(
            sw2["post_switch_venue_conformance"]["passed"], true,
            "{sw2:#}"
        );
        assert!(
            paper.join("supplementary.tex").is_file(),
            "appendix must split to supplementary.tex"
        );
        let aaai_main = std::fs::read_to_string(paper.join("main.tex")).unwrap();
        assert!(!aaai_main.contains("{hyperref}"), "{aaai_main}");
        assert!(!aaai_main.contains("{wrapfig}"), "{aaai_main}");
        assert!(!aaai_main.contains("\\appendix"), "{aaai_main}");
        if has_pdflatex {
            let (c2_raw, _) = run_paper_studio_tool(
                ws,
                1,
                "paper_compile",
                &json!({"project_dir": "paper", "attach_sheet": false}),
            )
            .unwrap();
            let c2: Value = serde_json::from_str(&c2_raw).unwrap();
            assert_eq!(
                c2["ok"], true,
                "migrated AAAI main.tex failed pdflatex: {c2:#}"
            );

            let (cs_raw, _) = run_paper_studio_tool(
                ws,
                1,
                "paper_compile",
                &json!({"project_dir": "paper", "main_file": "supplementary.tex", "attach_sheet": false}),
            )
            .unwrap();
            let cs: Value = serde_json::from_str(&cs_raw).unwrap();
            assert_eq!(
                cs["ok"], true,
                "split supplementary.tex failed pdflatex: {cs:#}"
            );
        }

        // 5. Rollback AAAI -> ACL, then rollback ACL -> original ICLR byte-for-byte!
        let (rb2_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({"action": "rollback", "project_dir": "paper"}),
        )
        .unwrap();
        let rb2: Value = serde_json::from_str(&rb2_raw).unwrap();
        assert_eq!(rb2["ok"], true, "{rb2:#}");
        assert!(
            !paper.join("supplementary.tex").exists(),
            "rollback must remove newly created supplementary.tex"
        );

        let (rb1_raw, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_switch_venue",
            &json!({"action": "rollback", "project_dir": "paper", "migration_id": mig1_id}),
        )
        .unwrap();
        let rb1: Value = serde_json::from_str(&rb1_raw).unwrap();
        assert_eq!(rb1["ok"], true, "{rb1:#}");
        assert_eq!(
            std::fs::read_to_string(paper.join("main.tex")).unwrap(),
            original_iclr_main,
            "rollback must restore original main.tex byte-for-byte"
        );
        assert!(
            paper.join("iclr2027_conference.sty").is_file(),
            "rollback must restore archived prior-venue .sty file"
        );
        assert!(
            !paper.join(".tofu_paper_meta.json").exists(),
            "rollback must remove meta if it did not exist prior to first switch"
        );
    }

    #[test]
    #[ignore = "opt-in read-only audit of a local manuscript directory via TOFU_AUDIT_LOCAL_PAPER_DIR"]
    fn inspect_local_manuscript_audit_gate() {
        let dir = std::env::var("TOFU_AUDIT_LOCAL_PAPER_DIR")
            .expect("set TOFU_AUDIT_LOCAL_PAPER_DIR to a paper directory");
        let path = PathBuf::from(dir);
        let parent = path.parent().expect("parent dir");
        let rel = path.file_name().unwrap().to_string_lossy().to_string();
        let (raw, _) = run_paper_studio_tool(
            parent,
            1,
            "paper_audit",
            &json!({"project_dir": rel, "venue": "ICML 2026"}),
        )
        .expect("paper_audit failed");
        let v: Value = serde_json::from_str(&raw).unwrap();
        println!("ready_for_submission = {}", v["ready_for_submission"]);
        println!("errors ({}):", v["errors"].as_array().map_or(0, Vec::len));
        for e in v["errors"].as_array().into_iter().flatten() {
            println!("  - {}", e.as_str().unwrap_or(""));
        }
        println!(
            "publication_craft_metrics = {}",
            serde_json::to_string_pretty(&v["publication_craft_audit"]["metrics"])
                .unwrap_or_default()
        );
        assert_eq!(v["ready_for_submission"], false);
    }

    #[test]
    fn paper_figure_exemplar_pack_returns_default_multi_venue_pack_and_bars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (raw, staged) = run_paper_figure(
            dir.path(),
            &json!({"action": "exemplar_pack", "category": "method_architecture"}),
        )
        .expect("exemplar_pack");
        assert!(staged.is_none());
        let v: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(v["ok"], true);
        assert_eq!(v["pack"]["id"], "qiguang_plus_ccfa_best");
        assert!(
            v["style_guide"]
                .as_str()
                .unwrap_or("")
                .contains("Macro-Stage Zoning"),
            "expected visual grammar in style_guide"
        );
        assert!(
            v["visual_jury_bars"]["min_aesthetic_craft_10"]
                .as_f64()
                .unwrap_or(0.0)
                >= 7.0
        );
    }

    #[test]
    fn paper_figure_export_pptx_extracts_vector_scene_and_writes_editable_pptx() {
        if figure_render::available_renderers(true).is_empty() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let html = r##"<!doctype html><html><head><style>
          body { margin:0; padding:8px; font-family:Inter,sans-serif; background:#FFFFFF; }
          .stage { display:flex; gap:14px; padding:10px; background:#F1F5F9; border:1px dashed #CBD5E1; border-radius:6px; }
          .card { background:#FFFFFF; border:1px solid #1D4E6E; border-radius:5px; padding:8px 10px; }
          .title { font-size:9pt; font-weight:700; color:#1E293B; }
          .sub { font-size:7.5pt; color:#475569; margin-top:3px; }
        </style></head><body>
          <div class="stage">
            <div class="card">
              <div class="title">{{ICON:brain:cobalt:14}} Input Query</div>
              <div class="sub">Boundary {{MATH:\tau_k|8|#1D4E6E}}</div>
            </div>
            <svg width="42" height="28" viewBox="0 0 42 28">
              <defs><marker id="arr" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto"><path d="M 0 0 L 10 5 L 0 10 z" fill="#1D4E6E"/></marker></defs>
              <line x1="2" y1="14" x2="36" y2="14" stroke="#1D4E6E" stroke-width="1.5" marker-end="url(#arr)"/>
            </svg>
            <div class="card">
              <div class="title">{{ICON:shield_check:teal:14}} Verified Output</div>
              <div class="sub">Pure Vector PPTX</div>
            </div>
          </div>
        </body></html>"##;

        let (raw, _) = run_paper_figure(
            dir.path(),
            &json!({
                "action": "export_pptx",
                "out_path": "paper/figures/fig_overview.pptx",
                "html": html,
                "width_mm": 165.0,
                "height_mm": 52.0,
                "title": "Overview Architecture"
            }),
        )
        .expect("export_pptx");
        let v: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(v["ok"], true, "{v:#}");
        let pptx = dir.path().join("paper/figures/fig_overview.pptx");
        let pptd = dir.path().join("paper/figures/fig_overview.pptd.json");
        assert!(pptx.is_file(), "pptx must be created");
        assert!(pptd.is_file(), "pptd sidecar must be created");
        assert!(
            v["export"]["element_counts"]["shapes"]
                .as_u64()
                .unwrap_or(0)
                >= 3,
            "expected Morandi stage + white cards as native PPTX shapes: {v:#}"
        );
        assert!(
            v["export"]["element_counts"]["connectors"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "expected SVG arrow as native PPTX connector: {v:#}"
        );
        assert!(
            v["export"]["element_counts"]["text_boxes"]
                .as_u64()
                .unwrap_or(0)
                >= 3,
            "expected editable PPTX text boxes: {v:#}"
        );
        assert!(
            v["export"]["element_counts"]["vector_svg_assets"]
                .as_u64()
                .unwrap_or(0)
                >= 2,
            "expected embedded vector SVG icons/math: {v:#}"
        );
    }

    #[test]
    fn paper_audit_blocks_failed_or_stale_dual_channel_visual_audit_receipt() {
        use tofu_paper::figure_visual_audit_receipt::{
            upsert_visual_receipt_entry, FigureVisualAuditReceiptEntry,
        };
        use tofu_research::research::figure_workshop::{
            evaluate_dual_channel_visual_consensus, DualChannelJudgeVerdict,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let paper = ws.join("paper");
        std::fs::create_dir_all(paper.join("figures")).expect("mkdir");
        let fig_pdf = paper.join("figures/fig1.pdf");
        std::fs::write(&fig_pdf, b"%PDF-1.7 fig1-bytes").expect("write fig");
        std::fs::write(
            paper.join("main.tex"),
            "\\documentclass{article}\n\\begin{document}\n\\begin{figure}[t]\\includegraphics[width=\\columnwidth]{figures/fig1.pdf}\\caption{Test}\\label{fig:1}\\end{figure}\n\\end{document}\n",
        )
        .expect("write tex");

        let sha = sha256_file_hex(&fig_pdf).expect("sha");
        let bad_judges = vec![DualChannelJudgeVerdict {
            judge_model: "vision-a".to_string(),
            creator_family: "google".to_string(),
            vision_inspected: true,
            blind_comprehension_10: 8.0,
            aesthetic_craft_10: 5.0,
            scientific_faithfulness_10: 8.2,
            exemplar_alignment_10: 5.5,
            reconstructed_message: "ok".to_string(),
            factual_mismatches: Vec::new(),
            visual_defects: vec!["cluttered".to_string()],
            actionable_fixes: vec!["simplify".to_string()],
        }];
        let bad_cons = evaluate_dual_channel_visual_consensus(bad_judges, false);
        upsert_visual_receipt_entry(
            &paper,
            FigureVisualAuditReceiptEntry::from_consensus(
                "figures/fig1.pdf".to_string(),
                sha,
                Some("fig:1".to_string()),
                "method_architecture".to_string(),
                "qiguang_chen".to_string(),
                &bad_cons,
                None,
                12345,
            ),
        )
        .expect("upsert");

        let (raw, _) =
            run_paper_studio_tool(ws, 1, "paper_audit", &json!({"project_dir": "paper"}))
                .expect("paper_audit");
        let v: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(v["ready_for_submission"], false);
        let errs = v["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            errs.contains("aesthetic_craft_low") && errs.contains("exemplar_alignment_low"),
            "paper_audit must block low aesthetic/exemplar visual jury receipts: {errs}"
        );
    }

    #[test]
    fn paper_audit_resolves_project_dir_relative_source_files_and_auto_discovers_summary_json() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let paper = ws.join("paper/acl2027");
        std::fs::create_dir_all(paper.join("data/gen10")).unwrap();
        std::fs::write(
            paper.join("data/gen10/summary.json"),
            r#"{"toolhop":{"foata_hybrid":{"em":0.21805,"f1":0.21810}}}"#,
        )
        .unwrap();
        std::fs::write(
            paper.join("main.tex"),
            r"\documentclass{article}
\begin{document}
\begin{abstract}
Our method achieves 21.8\% EM on ToolHop.
\end{abstract}
\section{Experiments}
\begin{tabular}{lc}
Foata-Hybrid & 21.8 \\
\end{tabular}
\end{document}
",
        )
        .unwrap();

        // Explicit project_dir-relative `source_files` must resolve under `paper/acl2027/`
        let (raw1, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_audit",
            &json!({
                "project_dir": "paper/acl2027",
                "source_files": ["data/gen10/summary.json"]
            }),
        )
        .expect("paper_audit explicit");
        let v1: Value = serde_json::from_str(&raw1).unwrap();
        assert!(
            v1["four_way_reconciliation"]["source_value_count"]
                .as_u64()
                .unwrap_or(0)
                >= 4,
            "expected project_dir-relative JSON values + x100 percentages: {v1:#}"
        );

        // Omitting `source_files` must auto-discover `data/gen10/summary.json`
        let (raw2, _) = run_paper_studio_tool(
            ws,
            1,
            "paper_audit",
            &json!({"project_dir": "paper/acl2027"}),
        )
        .expect("paper_audit auto");
        let v2: Value = serde_json::from_str(&raw2).unwrap();
        assert!(
            v2["four_way_reconciliation"]["source_value_count"]
                .as_u64()
                .unwrap_or(0)
                >= 4,
            "expected auto-discovered data/**/summary.json values: {v2:#}"
        );
    }

    #[test]
    fn paper_audit_blocks_unsound_proof_audit_receipt_and_passes_fresh_sound_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let paper = ws.join("paper");
        std::fs::create_dir_all(paper.join(".tofu")).unwrap();
        let tex = r"\documentclass{article}
\begin{document}
\section{Theory}
\begin{theorem}\label{thm:main}
For any acyclic graph $G$, adding one edge increases depth by at most $1$.
\end{theorem}
\begin{proof}
Trivial.
\end{proof}
\end{document}
";
        std::fs::write(paper.join("main.tex"), tex).unwrap();
        let ex = proof_audit::extract_formal_claims(tex);

        let bad_receipt = proof_audit::ProofAuditReceipt {
            schema: proof_audit::PROOF_AUDIT_SCHEMA.to_string(),
            claims_sha256: ex.claims_sha256.clone(),
            formal_claim_count: 1,
            proof_count: 1,
            algorithm_count: 0,
            verifier_model: "gpt-6.3-astra".to_string(),
            verifier_family: "openai".to_string(),
            evaluated_at_ms: 1000,
            all_sound: false,
            claims: vec![proof_audit::ProofClaimVerdict {
                label: "thm:main".to_string(),
                kind: "theorem".to_string(),
                sound: false,
                counterexample_found: true,
                counterexample:
                    "Concatenating two disjoint length-d chains increases depth from d to 2d."
                        .to_string(),
                ..proof_audit::ProofClaimVerdict::default()
            }],
            summary: "Counterexample breaks thm:main.".to_string(),
        };
        std::fs::write(
            paper.join(".tofu/proof_audit.json"),
            serde_json::to_string_pretty(&bad_receipt).unwrap(),
        )
        .unwrap();

        let (raw_bad, _) =
            run_paper_studio_tool(ws, 1, "paper_audit", &json!({"project_dir": "paper"}))
                .expect("paper_audit bad");
        let v_bad: Value = serde_json::from_str(&raw_bad).unwrap();
        assert_eq!(v_bad["proof_audit"]["passed"], false);
        assert!(v_bad["errors"]
            .to_string()
            .contains("proof_audit.counterexample_or_unsound"));

        let good_receipt = proof_audit::ProofAuditReceipt {
            all_sound: true,
            claims: vec![proof_audit::ProofClaimVerdict {
                label: "thm:main".to_string(),
                kind: "theorem".to_string(),
                sound: true,
                counterexample_found: false,
                ..proof_audit::ProofClaimVerdict::default()
            }],
            summary: "Sound.".to_string(),
            ..bad_receipt
        };
        std::fs::write(
            paper.join(".tofu/proof_audit.json"),
            serde_json::to_string_pretty(&good_receipt).unwrap(),
        )
        .unwrap();
        let (raw_good, _) =
            run_paper_studio_tool(ws, 1, "paper_audit", &json!({"project_dir": "paper"}))
                .expect("paper_audit good");
        let v_good: Value = serde_json::from_str(&raw_good).unwrap();
        assert_eq!(v_good["proof_audit"]["passed"], true);
        assert!(!v_good["errors"]
            .to_string()
            .contains("proof_audit.counterexample_or_unsound"));
    }

    #[test]
    fn paper_figure_accepts_file_path_aliases_and_emits_raster_heatmap_hints() {
        assert_eq!(
            extract_figure_input_path(&json!({"file_path": "figures/fig1.pdf"})),
            Some("figures/fig1.pdf")
        );
        assert_eq!(
            extract_figure_input_path(&json!({"figure_path": "figures/fig2.pdf"})),
            Some("figures/fig2.pdf")
        );
        assert_eq!(
            extract_figure_input_path(&json!({"path": "figures/fig3.pdf"})),
            Some("figures/fig3.pdf")
        );
        let hints = build_figure_geometry_hints(1, 4, 1, "result_chart");
        assert_eq!(hints.len(), 3);
        assert!(hints[0].contains("colliding text"));
        assert!(hints[1].contains("100%"));
        assert!(hints[2].contains("patches.Rectangle"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let err = run_paper_figure(
            tmp.path(),
            &json!({
                "action": "render_html",
                "html_path": "figures/missing.html",
                "out_path": "figures/out.pdf"
            }),
        )
        .expect_err("missing html_path must return error");
        assert!(err.contains("failed reading 'figures/missing.html'"));
    }
}
