//! Manuscript figure/panel layout extraction, measurement-sidecar verification,
//! and SHA-256 visual-audit receipt evaluation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tofu_research::research::figure_depth_audit::{
    audit_figures_with_style, FigureAuditInput, FigureAuditSummary, FigureRole, PanelAlignment,
};
use tofu_research::research::figures::PalettePreset;

use crate::bib_citations::strip_tex_comments;
use crate::tex_diagnostics::balanced_braces;

use super::{
    clean_latex_prose, iter_latex_environments, line_number_at_byte, path_to_posix,
    re_includegraphics, re_input_cmd, re_label_cmd, resolve_graphic_asset, PaperVisualAsset,
    WatchRecorder, FLOAT_ENVS,
};

fn parse_fraction_spec(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if !(trimmed.contains("\\linewidth")
        || trimmed.contains("\\textwidth")
        || trimmed.contains("\\columnwidth")
        || trimmed.contains("\\hsize"))
    {
        return None;
    }
    let num: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn parse_cm_spec(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if !trimmed.contains("cm") {
        return None;
    }
    let num: String = trimmed
        .chars()
        .skip_while(|c| !(c.is_ascii_digit() || *c == '.'))
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn figure_body_is_vector(body: &str) -> bool {
    body.contains("\\begin{tikzpicture}")
        || body.contains("\\begin{axis}")
        || body.contains("\\begin{groupplot}")
}

fn extract_tikz_node_texts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find("\\node") {
        let after_cmd = pos + rel + "\\node".len();
        let Some(open_rel) = body[after_cmd..].find('{') else {
            break;
        };
        let open = after_cmd + open_rel;
        let (raw, next) = balanced_braces(body, open);
        let cleaned = clean_latex_prose(&raw).trim().to_string();
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
        pos = next.max(after_cmd + 1);
    }
    out
}

fn extract_axis_label_texts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["xlabel", "ylabel"] {
        let mut pos = 0usize;
        while let Some(rel) = body[pos..].find(key) {
            let mut cursor = pos + rel + key.len();
            while cursor < body.len()
                && body[cursor..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '=')
            {
                cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
            }
            if body[cursor..].starts_with('{') {
                let (raw, next) = balanced_braces(body, cursor);
                let cleaned = clean_latex_prose(&raw).trim().to_string();
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
                pos = next.max(cursor + 1);
            } else {
                pos = cursor.max(pos + 1);
            }
        }
    }
    out
}

struct MiniPanelSpec {
    alignment: Option<PanelAlignment>,
    width_fraction: Option<f64>,
}

fn extract_minipages(body: &str) -> Vec<MiniPanelSpec> {
    let mut panels = Vec::new();
    let mut pos = 0usize;
    let needle = "\\begin{minipage}";
    while let Some(rel) = body[pos..].find(needle) {
        let mut cursor = pos + rel + needle.len();
        while cursor < body.len()
            && body[cursor..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
        }
        let mut alignment = None;
        if body[cursor..].starts_with('[') {
            if let Some(close) = body[cursor..].find(']') {
                alignment = match body[cursor + 1..cursor + close].trim() {
                    "t" => Some(PanelAlignment::Top),
                    "b" => Some(PanelAlignment::Bottom),
                    "c" => Some(PanelAlignment::Center),
                    _ => None,
                };
                cursor += close + 1;
            }
        }
        while cursor < body.len()
            && body[cursor..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
        }
        let mut width_fraction = None;
        if body[cursor..].starts_with('{') {
            width_fraction = parse_fraction_spec(&balanced_braces(body, cursor).0);
        }
        panels.push(MiniPanelSpec {
            alignment,
            width_fraction,
        });
        pos = cursor.max(pos + needle.len());
    }
    panels
}

pub(super) fn extract_panel_gutter_cm(body: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    for (needle, braced) in [
        ("\\hspace{", true),
        ("\\hspace*{", true),
        ("horizontal sep=", false),
    ] {
        let mut pos = 0usize;
        while let Some(rel) = body[pos..].find(needle) {
            let start = pos + rel + needle.len();
            let raw = if braced {
                // `needle` ends with `{`, so the opening brace is at `start - 1`.
                balanced_braces(body, start - 1).0
            } else if body[start..].starts_with('{') {
                balanced_braces(body, start).0
            } else {
                body[start..]
                    .split([',', ']', '}', '\n'])
                    .next()
                    .unwrap_or("")
                    .to_string()
            };
            if let Some(v) = parse_cm_spec(&raw) {
                best = Some(best.map_or(v, |b: f64| b.min(v)));
            }
            pos = start.max(pos + 1);
        }
    }
    best
}

fn extract_min_font_pt(body: &str) -> f64 {
    let mut min_pt = 10.0f64;
    for (cmd, pt) in [
        ("\\tiny", 5.0),
        ("\\scriptsize", 7.0),
        ("\\footnotesize", 8.0),
        ("\\small", 9.0),
        ("\\normalsize", 10.0),
    ] {
        if body.contains(cmd) && pt < min_pt {
            min_pt = pt;
        }
    }
    min_pt
}

fn detect_body_palette(body: &str) -> PalettePreset {
    let lower = body.to_ascii_lowercase();
    if lower.contains("0072b2") || lower.contains("okabe") {
        PalettePreset::OkabeIto
    } else if lower.contains("3c5488") || lower.contains("nature") || lower.contains("npg") {
        PalettePreset::Nature
    } else if lower.contains("003b73") || lower.contains("acl_classic") {
        PalettePreset::Acl
    } else {
        PalettePreset::Editorial
    }
}

fn overview_figure_audit_input(body: &str) -> FigureAuditInput {
    let mut input = FigureAuditInput {
        role: FigureRole::Other,
        box_count: None,
        concrete_examples: None,
        has_quantitative_values: None,
        labels: Vec::new(),
        label_budget_chars: None,
        is_decorative_only: false,
        prose_chars: None,
        caption_dependent: None,
        panel_width_fraction: None,
        panel_gutter_cm: None,
        panel_vertical_alignment: None,
        font_size_pt: None,
        palette: None,
        text_overlaps: None,
        graphic_overlaps: None,
        edge_clipped: None,
        t2i_assisted: None,
    };
    if !figure_body_is_vector(body) {
        return input;
    }
    let node_texts = extract_tikz_node_texts(body);
    let mut labels = node_texts.clone();
    for text in extract_axis_label_texts(body) {
        if !labels.contains(&text) {
            labels.push(text);
        }
    }
    let prose_chars: usize = node_texts.iter().map(|t| t.chars().count()).sum();
    let panels = extract_minipages(body);
    let (width_fraction, gutter_cm, alignment) = if panels.len() >= 2 {
        let min_width = panels
            .iter()
            .map(|p| p.width_fraction)
            .collect::<Option<Vec<f64>>>()
            .map(|widths| widths.into_iter().fold(f64::INFINITY, f64::min));
        let alignment = if panels
            .iter()
            .any(|p| p.alignment == Some(PanelAlignment::Top))
        {
            Some(PanelAlignment::Top)
        } else if panels
            .iter()
            .any(|p| p.alignment == Some(PanelAlignment::Bottom))
        {
            Some(PanelAlignment::Bottom)
        } else {
            Some(PanelAlignment::Center)
        };
        (min_width, extract_panel_gutter_cm(body), alignment)
    } else {
        (Some(1.0), Some(0.25), Some(PanelAlignment::Center))
    };
    input.role = if body.contains("\\begin{axis}") || body.contains("\\begin{groupplot}") {
        FigureRole::ResultChart
    } else if body.contains("hero_example") {
        FigureRole::ConceptHero
    } else {
        FigureRole::Other
    };
    input.has_quantitative_values = match input.role {
        FigureRole::ResultChart => {
            if body.contains("\\addplot") || body.contains("xbar") || body.contains("ybar") {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    };
    input.labels = labels;
    input.prose_chars = Some(prose_chars);
    input.caption_dependent = Some(input.labels.is_empty());
    input.panel_width_fraction = width_fraction;
    input.panel_gutter_cm = gutter_cm;
    input.panel_vertical_alignment = alignment;
    input.font_size_pt = Some(extract_min_font_pt(body));
    input.palette = Some(detect_body_palette(body));
    input
}

fn extract_overview_includegraphics_paths(tex_body: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(re) = re_includegraphics() {
        for cap in re.captures_iter(tex_body) {
            if let Some(m) = cap.get(1) {
                let target = m.as_str().trim();
                if !target.is_empty() && !out.iter().any(|p| p == target) {
                    out.push(target.to_string());
                }
            }
        }
    }
    out
}

struct FigureMeasurementBinding {
    labels: Vec<String>,
    abs_path: Option<PathBuf>,
    rel_from_root: Option<String>,
    is_vector: bool,
}

fn strip_figure_labels(body: &str) -> Vec<String> {
    let mut labels = Vec::new();
    if let Some(re) = re_label_cmd() {
        for cap in re.captures_iter(body) {
            if let Some(m) = cap.get(1) {
                let label = m.as_str().trim();
                if !label.is_empty() && !labels.iter().any(|l| l == label) {
                    labels.push(label.to_string());
                }
            }
        }
    }
    labels
}

fn build_figure_measurement_bindings(
    root: &Path,
    main_dir: &Path,
    graphicspaths: &[String],
    stripped: &[(String, String)],
) -> Vec<FigureMeasurementBinding> {
    let mut out = Vec::new();
    for (rel, raw) in stripped {
        for (env_name, _, body) in iter_latex_environments(raw, FLOAT_ENVS) {
            if !env_name.starts_with("figure") {
                continue;
            }
            let labels = strip_figure_labels(body);
            if labels.is_empty() {
                continue;
            }
            let src_dir = Path::new(rel)
                .parent()
                .map(|p| root.join(p))
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| main_dir.to_path_buf());
            let targets = extract_overview_includegraphics_paths(body);
            let mut abs_path = None;
            let mut rel_from_root = None;
            // Multi-graphic floats bind the primary (first) \includegraphics.
            if let Some(primary) = targets.first() {
                if let Some((resolved_rel, _)) =
                    resolve_graphic_asset(root, &src_dir, graphicspaths, primary)
                        .or_else(|| resolve_graphic_asset(root, main_dir, graphicspaths, primary))
                {
                    let abs = root.join(&resolved_rel);
                    if path_to_posix(root, &abs).as_deref() == Some(resolved_rel.as_str()) {
                        rel_from_root = Some(resolved_rel);
                        abs_path = Some(abs);
                    }
                }
            }
            out.push(FigureMeasurementBinding {
                labels,
                abs_path,
                rel_from_root,
                is_vector: figure_body_is_vector(body),
            });
        }
    }
    out
}

fn validate_figure_measurement_bindings(
    file: &crate::figure_measurements::FigureMeasurementsFile,
    bindings: &[FigureMeasurementBinding],
) -> bool {
    let mut used = Vec::new();
    for row in &file.figures {
        let mut matching = bindings
            .iter()
            .enumerate()
            .filter(|(_, binding)| binding.labels.iter().any(|l| l == &row.figure_label));
        let Some((idx, binding)) = matching.next() else {
            return false;
        };
        if matching.next().is_some() || used.contains(&idx) {
            return false;
        }
        used.push(idx);
        if binding.is_vector {
            return false;
        }
        let (Some(abs_path), Some(rel_from_root)) =
            (binding.abs_path.as_ref(), binding.rel_from_root.as_ref())
        else {
            return false;
        };
        if !crate::figure_measurements::row_bound_to_disk_pdf(row, rel_from_root, abs_path) {
            return false;
        }
    }
    true
}

pub(super) fn audit_overview_figures(
    sources: &[(String, String, Option<i64>)],
    figures: &[PaperVisualAsset],
) -> FigureAuditSummary {
    audit_overview_figures_with_receipts(None, None, None, &[], sources, figures, None)
}

pub(super) fn audit_overview_figures_with_receipts(
    root: Option<&Path>,
    main_dir: Option<&Path>,
    main_rel: Option<&str>,
    graphicspaths: &[String],
    sources: &[(String, String, Option<i64>)],
    figures: &[PaperVisualAsset],
    mut recorder: Option<&mut WatchRecorder>,
) -> FigureAuditSummary {
    let mut receipt_stores: Vec<(
        PathBuf,
        crate::figure_audit_receipt::FigureAuditReceiptStore,
    )> = Vec::new();
    if let Some(mdir) = main_dir {
        if let Some(ref mut rec) = recorder {
            rec.record_file(&mdir.join(crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_REL_PATH));
        }
        let store = crate::figure_audit_receipt::load_receipt_store(mdir);
        if !store.entries.is_empty() {
            receipt_stores.push((mdir.to_path_buf(), store));
        }
    }
    if let Some(r) = root {
        if let Some(ref mut rec) = recorder {
            rec.record_file(&r.join(crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_REL_PATH));
        }
        if main_dir != Some(r) {
            let store = crate::figure_audit_receipt::load_receipt_store(r);
            if !store.entries.is_empty() {
                receipt_stores.push((r.to_path_buf(), store));
            }
        }
    }

    let mut measurement_candidate: Option<crate::figure_measurements::FigureMeasurementsFile> =
        None;
    if let (Some(_), Some(mdir)) = (root, main_dir) {
        if let Some(rec) = recorder {
            rec.record_file(&mdir.join(crate::figure_measurements::FIGURE_MEASUREMENTS_REL_PATH));
        }
        if let Some(expected_main) = main_rel {
            if let Some(file) = crate::figure_measurements::load_figure_measurements(mdir) {
                if crate::figure_measurements::manuscript_path_matches(&file, expected_main) {
                    measurement_candidate = Some(file);
                }
            }
        }
    }

    let lookup_verified_receipt = |rel: &str,
                                   body: &str,
                                   float_labels: &[String]|
     -> Option<FigureAuditInput> {
        if receipt_stores.is_empty() || float_labels.is_empty() {
            return None;
        }
        let expected_labels: Vec<&str> = float_labels.iter().map(String::as_str).collect();
        let r = root?;
        let mdir = main_dir.unwrap_or(r);
        let src_dir = Path::new(rel)
            .parent()
            .map(|p| r.join(p))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| mdir.to_path_buf());
        let targets = extract_overview_includegraphics_paths(body);
        if targets.is_empty() {
            return None;
        }
        let mut verified_entries = Vec::new();
        for target in &targets {
            let resolved = resolve_graphic_asset(r, &src_dir, graphicspaths, target)
                .or_else(|| resolve_graphic_asset(r, mdir, graphicspaths, target));
            let Some((rel_from_root, _)) = resolved else {
                continue;
            };
            let abs_path = r.join(&rel_from_root);
            let rel_from_main = path_to_posix(mdir, &abs_path);
            let mut candidates: Vec<&str> = vec![rel_from_root.as_str(), target.as_str()];
            if let Some(rm) = rel_from_main.as_deref() {
                candidates.push(rm);
            }
            let mut matched = None;
            for (_store_root, store) in &receipt_stores {
                if let Some(entry) = crate::figure_audit_receipt::verified_receipt_for_disk_file(
                    store,
                    &abs_path,
                    &candidates,
                    &expected_labels,
                ) {
                    matched = Some(entry);
                    break;
                }
            }
            if let Some(entry) = matched {
                verified_entries.push(entry);
            }
        }
        if verified_entries.len() != targets.len() {
            return None;
        }
        // Exact float label binding: every entry must name one of this float's
        // actual TeX labels and all entries for a multi-graphic float must agree.
        let first_label = verified_entries[0].figure_label.as_deref()?;
        if !float_labels.iter().any(|l| l == first_label)
            || verified_entries
                .iter()
                .any(|e| e.figure_label.as_deref() != Some(first_label))
        {
            return None;
        }
        let first = &verified_entries[0];
        let first_role = first.role;
        let first_palette = first.palette;
        // Role/palette must agree across all graphics of one float; disagreement
        // is unverifiable evidence (fail-closed, never silently take the first).
        if verified_entries
            .iter()
            .any(|e| e.role != first_role || e.palette != first_palette)
        {
            return None;
        }
        let mut combined = first.to_audit_input();
        // Aggregate every graphic's measured defects: OR booleans, sum overlap
        // counts, so a defect on any non-first graphic still blocks.
        combined.text_overlaps = Some(
            verified_entries
                .iter()
                .map(|e| e.text_overlaps)
                .fold(0usize, usize::saturating_add),
        );
        combined.graphic_overlaps = Some(
            verified_entries
                .iter()
                .map(|e| e.graphic_overlaps)
                .fold(0usize, usize::saturating_add),
        );
        combined.edge_clipped = Some(verified_entries.iter().any(|e| e.edge_clipped));
        combined.t2i_assisted = Some(verified_entries.iter().any(|e| e.t2i_assisted));
        combined.is_decorative_only = verified_entries.iter().any(|e| e.is_decorative_only);
        if verified_entries.len() > 1 {
            combined.prose_chars = Some(
                verified_entries
                    .iter()
                    .map(|e| e.prose_chars)
                    .fold(0usize, usize::saturating_add),
            );
            combined.caption_dependent = Some(verified_entries.iter().all(|e| e.caption_dependent));
            combined.panel_width_fraction = Some(
                verified_entries
                    .iter()
                    .map(|e| e.panel_width_fraction)
                    .fold(f64::INFINITY, f64::min),
            );
            combined.panel_gutter_cm = Some(
                verified_entries
                    .iter()
                    .map(|e| e.panel_gutter_cm)
                    .fold(f64::INFINITY, f64::min),
            );
            combined.font_size_pt = Some(
                verified_entries
                    .iter()
                    .map(|e| e.font_size_pt)
                    .fold(f64::INFINITY, f64::min),
            );
            for e in verified_entries.iter().skip(1) {
                for lbl in &e.labels {
                    if !combined.labels.contains(lbl) {
                        combined.labels.push(lbl.clone());
                    }
                }
            }
        }
        Some(combined)
    };

    let stripped: Vec<(String, String)> = sources
        .iter()
        .map(|(rel, raw, _)| (rel.clone(), strip_tex_comments(raw)))
        .collect();
    let measurement_file = match (measurement_candidate, root, main_dir) {
        (Some(file), Some(root_path), Some(mdir)) => {
            let bindings =
                build_figure_measurement_bindings(root_path, mdir, graphicspaths, &stripped);
            if validate_figure_measurement_bindings(&file, &bindings) {
                Some(file)
            } else {
                None
            }
        }
        _ => None,
    };
    let lookup_verified_measurement = |body: &str| -> Option<FigureAuditInput> {
        let file = measurement_file.as_ref()?;
        let labels = strip_figure_labels(body);
        let mut matched: Option<&crate::figure_measurements::FigureMeasurementRow> = None;
        for row in &file.figures {
            if labels.iter().any(|l| l == &row.figure_label) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(row);
            }
        }
        Some(matched?.to_audit_input())
    };
    let source_map: HashMap<&str, &str> = stripped
        .iter()
        .map(|(rel, raw)| (rel.as_str(), raw.as_str()))
        .collect();
    let resolve_body = |rel: &str, body: &str| -> Option<String> {
        if figure_body_is_vector(body) {
            return Some(body.to_string());
        }
        let re = re_input_cmd()?;
        let base = rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        for cap in re.captures_iter(body) {
            let target = cap.get(1)?.as_str().trim();
            let mut candidates = Vec::new();
            if target.ends_with(".tex") || target.ends_with(".ltx") {
                candidates.push(target.to_string());
            } else {
                candidates.push(format!("{target}.tex"));
                candidates.push(target.to_string());
            }
            let with_base: Vec<String> = candidates
                .iter()
                .map(|c| {
                    if base.is_empty() {
                        c.clone()
                    } else {
                        format!("{base}/{c}")
                    }
                })
                .collect();
            for cand in with_base.into_iter().chain(candidates) {
                if let Some(found) = source_map.get(cand.as_str()) {
                    return Some((*found).to_string());
                }
            }
        }
        None
    };
    let mut inputs: Vec<(String, FigureAuditInput)> = Vec::new();
    for (rel, raw) in &stripped {
        for (env_name, span, body) in iter_latex_environments(raw, FLOAT_ENVS) {
            if !env_name.starts_with("figure") {
                continue;
            }
            let label = re_label_cmd()
                .and_then(|re| re.captures(body))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{rel}:{}", line_number_at_byte(raw, span.start)));
            let resolved_vec = resolve_body(rel, body);
            let effective_body = resolved_vec.as_deref().unwrap_or(body);
            let float_labels = strip_figure_labels(body);
            let audit_input = if let Some(measured_input) = lookup_verified_measurement(body) {
                if resolved_vec
                    .as_deref()
                    .is_none_or(|vec_body| !figure_body_is_vector(vec_body))
                {
                    measured_input
                } else if let Some(mut receipt_input) =
                    lookup_verified_receipt(rel, effective_body, &float_labels)
                {
                    if let Some(vec_body) =
                        resolved_vec.as_deref().filter(|b| figure_body_is_vector(b))
                    {
                        let vec_input = overview_figure_audit_input(vec_body);
                        for lbl in vec_input.labels {
                            if !receipt_input.labels.contains(&lbl) {
                                receipt_input.labels.push(lbl);
                            }
                        }
                        if !receipt_input.labels.is_empty() {
                            receipt_input.caption_dependent = Some(false);
                        }
                    }
                    receipt_input
                } else {
                    overview_figure_audit_input(resolved_vec.as_deref().unwrap_or(""))
                }
            } else if let Some(mut receipt_input) =
                lookup_verified_receipt(rel, effective_body, &float_labels)
            {
                if let Some(vec_body) = resolved_vec.as_deref().filter(|b| figure_body_is_vector(b))
                {
                    let vec_input = overview_figure_audit_input(vec_body);
                    for lbl in vec_input.labels {
                        if !receipt_input.labels.contains(&lbl) {
                            receipt_input.labels.push(lbl);
                        }
                    }
                    if !receipt_input.labels.is_empty() {
                        receipt_input.caption_dependent = Some(false);
                    }
                }
                receipt_input
            } else {
                overview_figure_audit_input(resolved_vec.as_deref().unwrap_or(""))
            };
            inputs.push((label, audit_input));
        }
    }
    if inputs.is_empty() {
        for asset in figures.iter().filter(|f| f.kind == "figure") {
            let name = if asset.label.is_empty() {
                asset
                    .asset_rel_path
                    .clone()
                    .unwrap_or_else(|| format!("figure{}", asset.index))
            } else {
                asset.label.clone()
            };
            let verified_opt = asset.asset_rel_path.as_deref().and_then(|rel_p| {
                if asset.label.trim().is_empty() {
                    return None;
                }
                let expected = [asset.label.as_str()];
                for (store_root, store) in &receipt_stores {
                    if let Some(entry) = crate::figure_audit_receipt::verified_receipt_for_asset(
                        store, store_root, rel_p, &expected,
                    ) {
                        return Some(entry.to_audit_input());
                    }
                }
                None
            });
            let entry_input = verified_opt.unwrap_or(FigureAuditInput {
                role: FigureRole::Other,
                box_count: None,
                concrete_examples: None,
                has_quantitative_values: None,
                labels: Vec::new(),
                label_budget_chars: None,
                is_decorative_only: false,
                prose_chars: None,
                caption_dependent: None,
                panel_width_fraction: None,
                panel_gutter_cm: None,
                panel_vertical_alignment: None,
                font_size_pt: None,
                palette: None,
                text_overlaps: None,
                graphic_overlaps: None,
                edge_clipped: None,
                t2i_assisted: None,
            });
            inputs.push((name, entry_input));
        }
    }
    audit_figures_with_style(&inputs)
}
