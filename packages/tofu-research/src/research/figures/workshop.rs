//! House-Style Figure Workshop (constraints, component layout, and asset generation).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::figure_depth_audit::FigureRole;
use super::{
    figure_preamble_packages, render_figure_spec_json, wrap_standalone_tex_at_width, PalettePreset,
    FIGURE_KINDS,
};

/// Machine-readable house-style constraints for one figure role. Emitted by the
/// figure workshop and consumed by the figure audit gate (`figure_depth_audit`),
/// so renderers and audits read one authority.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureStyleConstraints {
    pub role: FigureRole,
    pub default_palette: PalettePreset,
    pub allowed_palettes: Vec<PalettePreset>,
    pub standalone_border_pt: f64,
    pub min_inner_padding_pt: f64,
    pub min_panel_gutter_cm: f64,
    pub font_command: String,
    pub min_font_pt: f64,
    pub max_label_chars: usize,
    pub max_prose_chars: usize,
    pub default_width_cm: f64,
    pub min_panel_width_fraction: f64,
    pub max_panels_per_row: usize,
    pub standalone_without_caption: bool,
    pub forbid_large_prose_blocks: bool,
    pub forbid_caption_dependent_meaning: bool,
    pub forbid_narrow_panels: bool,
    pub forbid_top_aligned_panels: bool,
    pub forbid_cramped_panels: bool,
}

/// Executable house-style figure spec for one figure type/role in high-scoring
/// papers: margins/whitespace, text amount/font size, palette/style, layout,
/// standalone comprehension without caption, forbidden patterns, and the
/// machine-readable [`FigureStyleConstraints`] the audit gate enforces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HouseStyleSpec {
    pub role: FigureRole,
    pub kinds: Vec<String>,
    pub margins_whitespace: String,
    pub text_amount_font_size: String,
    pub palette_style: String,
    pub layout: String,
    pub standalone_comprehension: String,
    pub forbids: Vec<String>,
    pub constraints: FigureStyleConstraints,
}

const HOUSE_PALETTES: [PalettePreset; 4] = [
    PalettePreset::Editorial,
    PalettePreset::OkabeIto,
    PalettePreset::Nature,
    PalettePreset::Acl,
];

fn house_constraints(role: FigureRole) -> FigureStyleConstraints {
    let (
        font_command,
        max_label_chars,
        max_prose_chars,
        default_width_cm,
        min_panel_width_fraction,
        max_panels_per_row,
    ) = match role {
        FigureRole::ConceptHero => ("\\small", 32, 80, 8.2, 1.0, 1),
        FigureRole::MethodDiagram => ("\\footnotesize", 28, 96, 15.8, 0.40, 3),
        FigureRole::ResultChart => ("\\footnotesize", 28, 120, 15.8, 0.25, 4),
        FigureRole::Other => ("\\footnotesize", 32, 120, 15.8, 0.25, 4),
    };
    FigureStyleConstraints {
        role,
        default_palette: PalettePreset::Editorial,
        allowed_palettes: HOUSE_PALETTES.to_vec(),
        standalone_border_pt: 5.0,
        min_inner_padding_pt: 4.0,
        min_panel_gutter_cm: 0.25,
        font_command: font_command.to_string(),
        min_font_pt: 7.0,
        max_label_chars,
        max_prose_chars,
        default_width_cm,
        min_panel_width_fraction,
        max_panels_per_row,
        standalone_without_caption: true,
        forbid_large_prose_blocks: true,
        forbid_caption_dependent_meaning: true,
        forbid_narrow_panels: true,
        forbid_top_aligned_panels: true,
        forbid_cramped_panels: true,
    }
}

/// Figure kinds (including non-`FIGURE_KINDS` outputs like algorithm/table/csv)
/// mapped to the depth-audit role that owns the house style.
///
/// Also accepts the four canonical `FigureRole` snake_case names used by the
/// `paper_figure(role=...)` tool hint (`concept_hero`, `method_diagram`,
/// `result_chart`, `other`) so callers can pass either a role or a legacy
/// figure-kind alias without changing the mapping.
pub fn figure_role_for_kind(kind: &str) -> Option<FigureRole> {
    match kind.trim().to_lowercase().as_str() {
        "concept_hero" | "worked_example" | "hero_example" | "opening_figure"
        | "illustrated_hero" => Some(FigureRole::ConceptHero),
        "method_diagram"
        | "paradigm_contrast"
        | "contrast"
        | "illustrated_contrast"
        | "annotated_graphic"
        | "staged_pipeline"
        | "pipeline"
        | "architecture_flow"
        | "architecture"
        | "multibranch"
        | "qualitative_case"
        | "case_study"
        | "algorithm"
        | "takeaway"
        | "takeaway_box" => Some(FigureRole::MethodDiagram),
        "result_chart" | "line" | "scaling" | "curve" | "bar" | "ablation" | "stacked_bar"
        | "breakdown" | "pareto" | "tradeoff" | "multipanel" | "groupplot" | "heatmap"
        | "matrix" | "radar" | "spider" | "results_csv" | "csv" | "composite" => {
            Some(FigureRole::ResultChart)
        }
        "other" | "table" | "booktabs" | "table_spec" => Some(FigureRole::Other),
        _ => None,
    }
}

/// Emit the executable house-style spec for one figure role.
pub fn house_style_spec(role: FigureRole) -> HouseStyleSpec {
    let kinds = FIGURE_KINDS
        .iter()
        .filter(|kind| figure_role_for_kind(kind) == Some(role))
        .map(|kind| (*kind).to_string())
        .collect::<Vec<_>>();
    let (margins_whitespace, text_amount_font_size, palette_style, layout, standalone_comprehension) =
        match role {
            FigureRole::ConceptHero => (
                "Single-column vertical stack with a 5pt standalone border, at least 4pt inner padding in every node, and generous row gaps so no arrow touches a box edge; whitespace is deliberate, never a tight crop.",
                "One short concrete noun phrase per stage (max 32 chars) and a single scenario header (max 80 chars prose block); \\small sans-serif; never \\tiny.",
                "Editorial palette by default (colorblind-tested); one accent per semantic role (input/process/output); no decorative fills or gradients.",
                "Single column, full canvas width, centered vertical sequence of 3-6 equal-width stages with straight downward arrows; never multi-column, never top-aligned.",
                "The scenario header, stage names and input->process->output ordering carry the full message; the caption only adds context, never meaning.",
            ),
            FigureRole::MethodDiagram => (
                "5pt standalone border, grouped tinted stage containers with >=4pt inner padding and >=0.25cm inter-panel gutters; boxes in a row share a uniform height so whitespace is balanced.",
                "Short node titles and subtitles (max 28 chars labels, max 96 chars per block); \\footnotesize sans-serif; no prose sentences inside nodes.",
                "Editorial palette by default; one accent per semantic role (novel/invariant/io/failure) with muted tinted containers and readable text contrast.",
                "Wide two-column canvas with left-to-right flow, vertically centered parallel branches, and at most 3 panels per row; side panels are >=40% canvas width.",
                "Every box, arrow, edge label and legend entry names its own meaning; the caption never supplies the reading order or missing definitions.",
            ),
            FigureRole::ResultChart => (
                "5pt standalone border, generous plot margins and >=4pt padding around labels, legends and value annotations; no clipped ticks or crowded edges.",
                "Short axis, tick and legend labels (max 28 chars; value labels <= 120 chars prose total); \\footnotesize sans-serif; units on every quantitative axis and direct value labels instead of caption-decoded series.",
                "Editorial palette by default with 'Ours' on the primary series color and colorblind-tested contrast; no 3D shading, grid clutter or rainbow colormaps.",
                "Wide two-column chart or 1x2 / 2x2 / 3x2 panel grid; panels >=25% canvas width with >=0.25cm gutters and vertically centered alignment, sharing one top-centered legend; never narrow, top-aligned or cramped strips.",
                "Axis labels, units, legend entries, reference lines and panel subcaptions state what is plotted; the caption only explains context, never which curve is ours or what values mean.",
            ),
            FigureRole::Other => (
                "5pt standalone border, >=4pt inner padding and >=0.25cm panel gutters; balanced whitespace with no crowded edges.",
                "Labels max 32 chars and any single prose block max 120 chars; \\footnotesize sans-serif; no prose paragraphs.",
                "Editorial palette by default (colorblind-tested); neutral muted fills with one accent for emphasis.",
                "Full-width or balanced panel grid of at most 4 panels per row, each >=25% canvas width, vertically centered; never narrow, top-aligned or cramped.",
                "The figure is self-explanatory from its own labels, legend and values; the caption adds context only.",
            ),
        };
    HouseStyleSpec {
        role,
        kinds,
        margins_whitespace: margins_whitespace.to_string(),
        text_amount_font_size: text_amount_font_size.to_string(),
        palette_style: palette_style.to_string(),
        layout: layout.to_string(),
        standalone_comprehension: standalone_comprehension.to_string(),
        forbids: vec![
            "large_prose_block".to_string(),
            "caption_dependent_meaning".to_string(),
            "narrow_panel".to_string(),
            "top_aligned_panel".to_string(),
            "cramped_panel".to_string(),
            "decorative_only".to_string(),
        ],
        constraints: house_constraints(role),
    }
}

/// House-style spec for a concrete figure kind (`line`, `bar`, `concept_hero`, ...).
pub fn house_style_spec_for_kind(kind: &str) -> Result<HouseStyleSpec, String> {
    figure_role_for_kind(kind)
        .map(house_style_spec)
        .ok_or_else(|| format!("unsupported figure kind for house style: {kind}"))
}

/// Machine-readable constraints for one role (the figure audit gate's input).
pub fn house_style_constraints(role: FigureRole) -> FigureStyleConstraints {
    house_constraints(role)
}

/// All role house-style specs as one machine-readable JSON document.
pub fn house_style_workshop_json() -> Value {
    serde_json::json!({
        "schema": "tofu.paper.figure_house_style/v1",
        "roles": [
            house_style_spec(FigureRole::ConceptHero),
            house_style_spec(FigureRole::MethodDiagram),
            house_style_spec(FigureRole::ResultChart),
            house_style_spec(FigureRole::Other),
        ],
    })
}

/// One panel/component requested from the figure workshop layout API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureComponent {
    pub id: String,
    pub kind: String,
    /// Relative width inside its row (sum of one row <= 1.0); defaults to an even split.
    #[serde(default)]
    pub width_fraction: Option<f64>,
    /// Optional in-figure text (checked against the house prose budget).
    #[serde(default)]
    pub text: Option<String>,
}

/// One placed component in a house-style layout (always vertically centered).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentPlacement {
    pub id: String,
    pub kind: String,
    pub row: usize,
    pub col: usize,
    pub width_cm: f64,
    pub width_fraction: f64,
    pub vertical_alignment: String,
}

/// Deterministic component layout for a multi-panel figure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureComponentLayout {
    pub role: FigureRole,
    pub total_width_cm: f64,
    pub rows: usize,
    pub columns: usize,
    pub gutter_cm: f64,
    pub placements: Vec<ComponentPlacement>,
}

/// Component layout API: place components into balanced rows that obey the role's
/// house style (no large prose blocks, no narrow panels, no top-aligned panels,
/// no cramped gutters or more than `max_panels_per_row` panels per row).
pub fn plan_figure_components(
    role: FigureRole,
    components: &[FigureComponent],
    total_width_cm: Option<f64>,
) -> Result<FigureComponentLayout, String> {
    let style = house_constraints(role);
    let total_width_cm = total_width_cm.unwrap_or(style.default_width_cm);
    let mut problems = Vec::new();
    if components.is_empty() {
        problems.push("figure layout requires at least one component".to_string());
    }
    if !total_width_cm.is_finite() || total_width_cm <= 0.0 {
        problems.push(format!(
            "total_width_cm must be positive, got {total_width_cm}"
        ));
    }
    for (idx, comp) in components.iter().enumerate() {
        if comp.id.trim().is_empty() {
            problems.push(format!("components[{idx}] needs a nonempty id"));
        }
        if figure_role_for_kind(&comp.kind).is_none() {
            problems.push(format!(
                "components[{idx}] has unsupported kind {:?}",
                comp.kind
            ));
        }
        if let Some(text) = comp.text.as_deref() {
            let chars = text.trim().chars().count();
            if style.forbid_large_prose_blocks && chars > style.max_prose_chars {
                problems.push(format!(
                    "components[{idx}] text block of {chars} chars exceeds house prose budget of {} chars (large_prose_block)",
                    style.max_prose_chars
                ));
            }
        }
        if let Some(frac) = comp.width_fraction {
            if !frac.is_finite() || frac <= 0.0 || frac > 1.0 {
                problems.push(format!(
                    "components[{idx}] width_fraction must be in (0, 1], got {frac}"
                ));
            } else if style.forbid_narrow_panels && frac + 1e-9 < style.min_panel_width_fraction {
                problems.push(format!(
                    "components[{idx}] width_fraction {frac} is below the {role:?} house minimum {} (narrow_panel)",
                    style.min_panel_width_fraction
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }

    // Split into rows of at most `max_panels_per_row`; explicit fractions pack a row
    // until they would exceed the canvas, default fractions split each row evenly.
    let max_per_row = style.max_panels_per_row.max(1);
    let rows_total = components.len().div_ceil(max_per_row);
    let mut placements = Vec::new();
    let mut columns = 1usize;
    let mut cursor = 0usize;
    for row in 0..rows_total {
        let remaining = components.len() - cursor;
        let rows_left = rows_total - row;
        let min_for_later = rows_left.saturating_sub(1);
        let mut row_end = cursor + max_per_row.min(remaining.saturating_sub(min_for_later));
        if components[cursor..row_end]
            .iter()
            .all(|c| c.width_fraction.is_some())
        {
            let mut used = 0.0f64;
            row_end = cursor;
            while row_end < components.len() && row_end - cursor < max_per_row {
                let frac = components[row_end].width_fraction.unwrap_or(1.0);
                if row_end > cursor && used + frac > 1.0 + 1e-9 {
                    break;
                }
                used += frac;
                row_end += 1;
            }
        }
        let row_indices: Vec<usize> = (cursor..row_end).collect();
        let n = row_indices.len().max(1);
        columns = columns.max(n);
        let even = 1.0 / n as f64;
        let gutter = style.min_panel_gutter_cm;
        let usable = (total_width_cm - gutter * (n.saturating_sub(1)) as f64).max(0.0);
        let mut fracs = Vec::with_capacity(n);
        for &idx in &row_indices {
            let frac = components[idx].width_fraction.unwrap_or(even);
            if style.forbid_narrow_panels && frac + 1e-9 < style.min_panel_width_fraction {
                problems.push(format!(
                    "components[{idx}] default width_fraction {frac:.3} is below the {role:?} house minimum {} (narrow_panel)",
                    style.min_panel_width_fraction
                ));
            }
            fracs.push(frac);
        }
        let total_frac: f64 = fracs.iter().sum();
        if total_frac > 1.0 + 1e-9 {
            problems.push(format!(
                "row {row} width_fraction sum {total_frac:.3} exceeds 1.0"
            ));
        }
        for (col, &idx) in row_indices.iter().enumerate() {
            let frac = fracs[col];
            placements.push(ComponentPlacement {
                id: components[idx].id.clone(),
                kind: components[idx].kind.clone(),
                row,
                col,
                width_cm: frac * usable,
                width_fraction: frac,
                vertical_alignment: "center".to_string(),
            });
        }
        cursor = row_end.max(cursor + 1);
        if cursor >= components.len() {
            break;
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(FigureComponentLayout {
        role,
        total_width_cm,
        rows: placements.iter().map(|p| p.row).max().map_or(0, |r| r + 1),
        columns,
        gutter_cm: style.min_panel_gutter_cm,
        placements,
    })
}

/// Generated figure assets: body TeX, standalone compilable document, preamble and palette.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAsset {
    pub kind: String,
    pub palette: PalettePreset,
    pub width_cm: f64,
    pub tex: String,
    pub standalone_tex: String,
    pub preamble: String,
}

/// Assets generation API: render a typed figure spec JSON into its body TeX plus a
/// self-contained `standalone` document and preamble under the house palette.
pub fn generate_figure_assets(
    kind: &str,
    spec: &Value,
    palette: Option<PalettePreset>,
    width_cm: Option<f64>,
) -> Result<FigureAsset, String> {
    let resolved_kind = if kind.trim().is_empty() {
        spec["kind"].as_str().unwrap_or("")
    } else {
        kind.trim()
    };
    let resolved_kind = resolved_kind.trim();
    let role = figure_role_for_kind(resolved_kind)
        .ok_or_else(|| format!("unsupported figure kind for house style: {resolved_kind}"))?;
    let style = house_constraints(role);
    let width_cm = width_cm.unwrap_or(style.default_width_cm);
    if !width_cm.is_finite() || width_cm <= 0.0 {
        return Err(format!("width_cm must be positive, got {width_cm}"));
    }
    let palette = palette.unwrap_or(style.default_palette);
    if !style.allowed_palettes.contains(&palette) {
        return Err(format!(
            "palette {palette:?} is not allowed by the {role:?} house style"
        ));
    }
    let tex = render_figure_spec_json(spec)?;
    let standalone_tex = wrap_standalone_tex_at_width(&tex, palette, width_cm);
    Ok(FigureAsset {
        kind: resolved_kind.to_string(),
        palette,
        width_cm,
        tex,
        standalone_tex,
        preamble: figure_preamble_packages(palette),
    })
}
