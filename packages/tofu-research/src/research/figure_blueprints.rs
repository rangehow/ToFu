//! Four-Category Top-Venue Academic Pure-Vector Figure Blueprint Engine.
//!
//! Empirically modeled on 2024–2026 ICML / NeurIPS / ICLR / ACL Best,
//! Outstanding, and Oral papers (`contracts/paper_craft_exemplars_v1.json`):
//! 1. **Problem & Motivation (`worked_contrast`, `shift_scatter`)**:
//!    Concrete worked failure-vs.-solution traces & real numeric before/after
//!    arrow-shift plots (modeled on ICLR 2026 Outstanding `2505.06120`, ICML
//!    2025 Outstanding `2502.00640`).
//! 2. **Mechanism Explanation (`token_mask_grid`, `equation_contrast`,
//!    `phase_curve`)**:
//!    Visual-first token/block grids, 2D sparse masks, proportional byte/memory
//!    strips, shaded LaTeX equation diffs, and analytical phase diagrams
//!    (modeled on ACL 2025 Best `2502.11089`, NeurIPS 2025 Best `2505.17638`,
//!    NeurIPS 2024 Oral `2405.14734`).
//! 3. **Method & Architecture (`architecture_schematic`)**:
//!    Authentic geometric primitives (trapezoid projections, module blocks,
//!    circular mathematical operators, storage cylinders, gates, dashed stage
//!    containers, orthogonal arrows) with hairline charcoal strokes and muted
//!    editorial hierarchy (modeled on NeurIPS 2025 Best `2505.06708`).
//! 4. **Experimental Results (`line_chart`, `bar_chart`, `pareto_chart`,
//!    `heatmap_chart`)**:
//!    Native pure-Rust SVG publication plotter with open two-spine axes,
//!    desaturated palettes, white-halo markers, calibrated `[0, 1]` bounds,
//!    collision-free direct labels, shaded CI/gap ribbons, and zero arrows
//!    slicing across curves.
//!
//! All equations use `{{MATH:...}}` (expanded via `figure_math::expand_math_macros`
//! to authentic Computer Modern pure-vector SVG paths) and zero Tailwind SaaS
//! KPI-card clutter.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Publication editorial theme (desaturated academic color hierarchy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcademicTheme {
    #[default]
    Editorial,
    Nature,
    OkabeIto,
    Acl,
}

impl AcademicTheme {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "nature" | "npg" => Self::Nature,
            "okabe_ito" | "okabe-ito" | "colorblind" => Self::OkabeIto,
            "acl" | "acl_classic" => Self::Acl,
            _ => Self::Editorial,
        }
    }

    /// 6 harmonious desaturated series colors (primary proposed accent first).
    pub const fn series(self) -> [&'static str; 6] {
        match self {
            Self::Editorial => [
                "#2B5B84", // slate cobalt (primary / ours)
                "#2E7D6B", // sage teal (secondary ours / neural)
                "#C85A32", // muted terracotta (strong baseline / failure)
                "#8C6D1F", // warm ochre
                "#6B5B95", // muted plum
                "#64748B", // cool slate gray
            ],
            Self::Nature => [
                "#3C5488", "#00A087", "#E64B35", "#F39B7F", "#8491B4", "#7E6148",
            ],
            Self::OkabeIto => [
                "#0072B2", "#009E73", "#D55E00", "#E69F00", "#CC79A7", "#56B4E9",
            ],
            Self::Acl => [
                "#1F4E79", "#3B7A57", "#B84A39", "#C5892B", "#6A5ACD", "#5A6577",
            ],
        }
    }

    /// Soft pale tint fills matching `series()`.
    pub const fn tints(self) -> [&'static str; 6] {
        match self {
            Self::Editorial => [
                "#EBF2F8", "#EBF6F3", "#FBF0EB", "#FAF5E6", "#F2EFF7", "#F3F5F8",
            ],
            Self::Nature => [
                "#ECEFF5", "#E8F6F4", "#FCEEEB", "#FDF3EF", "#F0F2F6", "#F3EFEA",
            ],
            Self::OkabeIto => [
                "#E7F2F9", "#E7F6F1", "#FBEFE7", "#FCF5E6", "#F9EEF4", "#ECF6FC",
            ],
            Self::Acl => [
                "#EAF0F6", "#ECF4EF", "#F9ECEA", "#FAF4E7", "#F0EEF9", "#F1F3F6",
            ],
        }
    }

    pub const fn ink(self) -> &'static str {
        "#1E293B"
    }
    pub const fn muted(self) -> &'static str {
        "#475569"
    }
    pub const fn hairline(self) -> &'static str {
        "#CBD5E1"
    }
    pub const fn grid(self) -> &'static str {
        "#E5E7EB"
    }
    pub const fn zone_bg(self) -> &'static str {
        "#F8F9FB"
    }
}

/// Top-level unified multi-panel pure-vector figure specification spanning all 4 categories.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FigureBlueprintSpec {
    /// Physical PDF width in mm (`165.0` for full-width `figure*`, `80.0` for single-column `figure`).
    #[serde(default = "default_bp_width")]
    pub width_mm: f64,
    /// Physical PDF height in mm.
    #[serde(default = "default_bp_height")]
    pub height_mm: f64,
    #[serde(default)]
    pub theme: AcademicTheme,
    /// `"row"` (1xN) or `"grid"` (2x2 for 4 panels).
    #[serde(default = "default_layout_mode")]
    pub layout: String,
    /// Optional subtle vertical rule between side-by-side panels (default false for clean academic air).
    #[serde(default)]
    pub panel_dividers: bool,
    pub panels: Vec<BlueprintPanel>,
}

fn default_bp_width() -> f64 {
    165.0
}
fn default_bp_height() -> f64 {
    68.0
}
fn default_layout_mode() -> String {
    "row".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlueprintPanel {
    /// Short panel tag, e.g. `"(a)"` or `""`.
    #[serde(default)]
    pub tag: String,
    /// Concise panel title (supports inline `{{MATH:...}}`).
    pub title: String,
    /// Relative horizontal width weight in row layouts (default `1.0`).
    #[serde(default = "default_w")]
    pub width_weight: f64,
    #[serde(flatten)]
    pub content: PanelContent,
}

fn default_w() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PanelContent {
    // ── Category 1: Problem & Motivation ────────────────────────────────
    WorkedContrast {
        #[serde(default)]
        shared_input_label: Option<String>,
        #[serde(default)]
        shared_input_text: Option<String>,
        branches: Vec<ContrastBranch>,
    },
    ShiftScatter {
        xlabel: String,
        ylabel: String,
        #[serde(default)]
        x_min: Option<f64>,
        #[serde(default)]
        x_max: Option<f64>,
        #[serde(default)]
        y_min: Option<f64>,
        #[serde(default)]
        y_max: Option<f64>,
        #[serde(default)]
        before_label: Option<String>,
        #[serde(default)]
        after_label: Option<String>,
        points: Vec<ShiftPoint>,
    },

    // ── Category 2: Mechanism Explanation ───────────────────────────────
    TokenMaskGrid {
        #[serde(default)]
        query_label: Option<String>,
        #[serde(default)]
        tokens: Vec<TokenScoreCell>,
        #[serde(default)]
        threshold_label: Option<String>,
        #[serde(default)]
        threshold_fraction: Option<f64>,
        #[serde(default)]
        mask_title: Option<String>,
        /// 2D matrix rows of cell states: `0` = ignored/empty, `1` = kept/active, `2` = pruned/evicted, `3` = highlight/anchor.
        #[serde(default)]
        mask_rows: Vec<Vec<u8>>,
        #[serde(default)]
        mask_legend: Vec<String>,
        #[serde(default)]
        memory_title: Option<String>,
        #[serde(default)]
        memory_segments: Vec<MemoryStripSegment>,
        #[serde(default)]
        equation_latex: Option<String>,
    },
    EquationContrast {
        items: Vec<EquationVariant>,
        #[serde(default)]
        takeaway: Option<String>,
    },
    PhaseCurve {
        xlabel: String,
        ylabel: String,
        #[serde(default)]
        x_ticks: Vec<String>,
        #[serde(default)]
        regimes: Vec<PhaseRegimeBand>,
        curves: Vec<AnalyticalCurve>,
        #[serde(default)]
        vlines: Vec<VerticalMarker>,
    },

    // ── Category 3: Method & Architecture ───────────────────────────────
    ArchitectureSchematic {
        /// Vertical stages rendered top-to-bottom (or left-to-right when `horizontal: true`).
        #[serde(default)]
        horizontal: bool,
        stages: Vec<ArchStage>,
        #[serde(default)]
        legend: Vec<ArchLegendItem>,
    },

    // ── Category 4: Experimental Result Charts ──────────────────────────
    LineChart {
        xlabel: String,
        ylabel: String,
        #[serde(default)]
        log_x: bool,
        #[serde(default)]
        log_y: bool,
        #[serde(default)]
        x_tick_labels: Vec<(f64, String)>,
        #[serde(default)]
        y_min: Option<f64>,
        #[serde(default)]
        y_max: Option<f64>,
        #[serde(default)]
        baseline_y: Option<f64>,
        #[serde(default)]
        baseline_label: Option<String>,
        /// Optional `[series_a_idx, series_b_idx]` to gently shade lift between two curves.
        #[serde(default)]
        shade_between: Option<[usize; 2]>,
        series: Vec<PlotSeries>,
        #[serde(default)]
        secondary_ylabel: Option<String>,
        #[serde(default)]
        secondary_log_y: bool,
        #[serde(default)]
        secondary_series: Option<PlotSeries>,
        #[serde(default)]
        callouts: Vec<PointCallout>,
    },
    BarChart {
        ylabel: String,
        categories: Vec<String>,
        #[serde(default)]
        y_min: Option<f64>,
        #[serde(default)]
        y_max: Option<f64>,
        #[serde(default)]
        baseline_y: Option<f64>,
        #[serde(default)]
        baseline_label: Option<String>,
        #[serde(default)]
        show_values: bool,
        /// Optional vertical divider placed after category index `i` (e.g. Qwen | Llama).
        #[serde(default)]
        divider_after: Option<usize>,
        series: Vec<BarSeries>,
        #[serde(default)]
        delta_tags: Vec<BarDeltaTag>,
    },
    ParetoChart {
        xlabel: String,
        ylabel: String,
        #[serde(default)]
        log_x: bool,
        #[serde(default)]
        x_min: Option<f64>,
        #[serde(default)]
        x_max: Option<f64>,
        #[serde(default)]
        y_min: Option<f64>,
        #[serde(default)]
        y_max: Option<f64>,
        #[serde(default)]
        better_corner: Option<String>,
        #[serde(default)]
        curves: Vec<ParetoCurve>,
        #[serde(default)]
        points: Vec<ParetoPoint>,
    },
    HeatmapChart {
        row_labels: Vec<String>,
        col_labels: Vec<String>,
        values: Vec<Vec<f64>>,
        #[serde(default)]
        value_format: Option<String>,
        #[serde(default)]
        color_scale: Option<String>,
        #[serde(default)]
        colorbar_label: Option<String>,
    },
}

// ── Supporting Spec Structs ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContrastBranch {
    pub title: String,
    /// `"baseline"` (muted terracotta/gray) | `"ours"` (slate cobalt/sage teal) | `"neutral"`
    #[serde(default)]
    pub role: String,
    pub steps: Vec<ContrastStep>,
    #[serde(default)]
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContrastStep {
    pub tag: String,
    pub text: String,
    #[serde(default)]
    pub highlight: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShiftPoint {
    pub label: String,
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenScoreCell {
    pub token: String,
    pub metric_label: String,
    /// Normalized bar height `[0.0, 1.0]`.
    pub magnitude: f64,
    /// `"keep"` | `"prune"` | `"anchor"`
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryStripSegment {
    pub label: String,
    pub size_label: String,
    pub bytes: f64,
    /// `"primary"` | `"secondary"` | `"muted"` | `"accent"`
    #[serde(default)]
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquationVariant {
    pub name: String,
    /// Raw LaTeX math expression (rendered via `{{MATH:...}}`).
    pub latex: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub is_ours: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseRegimeBand {
    pub x0: f64,
    pub x1: f64,
    pub label: String,
    /// `"good"` | `"bad"` | `"neutral"`
    #[serde(default)]
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyticalCurve {
    pub name: String,
    /// Normalized `(x, y)` pairs in `[0, 1] x [0, 1]`.
    pub points: Vec<(f64, f64)>,
    #[serde(default)]
    pub dashed: bool,
    #[serde(default)]
    pub color_idx: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerticalMarker {
    pub x: f64,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchStage {
    #[serde(default)]
    pub group_label: Option<String>,
    #[serde(default)]
    pub edge_from_prev: Option<String>,
    pub nodes: Vec<ArchNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchNode {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    /// `"block"` | `"trapezoid"` | `"operator"` | `"storage"` | `"gate"`
    #[serde(default)]
    pub shape: String,
    /// `"neutral"` | `"novel"` | `"secondary"` | `"muted"`
    #[serde(default)]
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchLegendItem {
    pub label: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlotPoint {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub err: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlotSeries {
    pub name: String,
    pub points: Vec<PlotPoint>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub dashed: bool,
    #[serde(default)]
    pub color_idx: Option<usize>,
    /// Optional marker: `"circle"` | `"square"` | `"triangle"` | `"diamond"`
    #[serde(default)]
    pub marker: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointCallout {
    pub x: f64,
    pub y: f64,
    pub text: String,
    #[serde(default)]
    pub dx_px: f64,
    #[serde(default)]
    pub dy_px: f64,
    #[serde(default)]
    pub color_idx: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarSeries {
    pub name: String,
    pub values: Vec<f64>,
    #[serde(default)]
    pub errors: Vec<Option<f64>>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub color_idx: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarDeltaTag {
    pub category_idx: usize,
    pub series_idx: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoCurve {
    pub name: String,
    pub points: Vec<(f64, f64, Option<String>)>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub dashed: bool,
    #[serde(default)]
    pub color_idx: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoPoint {
    pub label: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub color_idx: Option<usize>,
    #[serde(default)]
    pub marker: Option<String>,
}

// ── Escaping & Math-Aware HTML Helpers ──────────────────────────────────

/// Escape HTML while preserving `{{MATH:...}}` and `{{ICON:...}}` macros verbatim
/// so they expand downstream into pure-vector `<svg>` paths.
fn esc_preserve_macros(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if s[i..].starts_with("{{MATH:") || s[i..].starts_with("{{ICON:") {
            // Find balanced `}}`
            let mut j = i + 2;
            let mut depth = 0usize;
            let mut end = None;
            while j + 1 < bytes.len() {
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'{' {
                    depth += 1;
                } else if bytes[j] == b'}' {
                    if depth == 0 && bytes[j + 1] == b'}' {
                        end = Some(j + 2);
                        break;
                    }
                    depth = depth.saturating_sub(1);
                }
                j += 1;
            }
            if let Some(e) = end {
                out.push_str(&s[i..e]);
                i = e;
                continue;
            }
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
        i += ch.len_utf8();
    }
    out
}

fn esc_svg(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn fmt_tick(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let abs = v.abs();
    if abs == 0.0 {
        return "0".to_string();
    }
    if abs >= 1_000_000.0 {
        let m = v / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round() as i64)
        } else {
            format!("{m:.1}M")
        }
    } else if abs >= 10_000.0 {
        let k = v / 1_000.0;
        format!("{}k", k.round() as i64)
    } else if abs >= 1_000.0 {
        let k = v / 1_000.0;
        if (k - k.round()).abs() < 0.05 {
            format!("{}k", k.round() as i64)
        } else {
            format!("{k:.1}k")
        }
    } else if abs >= 1.0 {
        if (v - v.round()).abs() < 1e-4 {
            format!("{}", v.round() as i64)
        } else {
            format!("{v:.1}")
        }
    } else {
        format!("{v:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn nice_linear_ticks(lo: f64, hi: f64, target_count: usize) -> Vec<f64> {
    if !lo.is_finite() || !hi.is_finite() || hi <= lo {
        return vec![lo, hi];
    }
    let range = hi - lo;
    let rough = range / (target_count.max(2) as f64);
    let mag = 10.0_f64.powf(rough.log10().floor());
    let norm = rough / mag;
    let step = if norm <= 1.5 {
        1.0 * mag
    } else if norm <= 3.0 {
        2.0 * mag
    } else if norm <= 7.0 {
        5.0 * mag
    } else {
        10.0 * mag
    };
    let start = (lo / step).ceil() * step;
    let mut ticks = Vec::new();
    let mut cur = start;
    let mut guard = 0usize;
    while cur <= hi + step * 0.01 && guard < 16 {
        let clean = if cur.abs() < step * 1e-6 { 0.0 } else { cur };
        ticks.push(clean);
        cur += step;
        guard += 1;
    }
    if ticks.len() < 2 {
        vec![lo, hi]
    } else {
        ticks
    }
}

fn log_ticks(lo: f64, hi: f64) -> Vec<f64> {
    let min_p = lo.max(1e-6).log10().floor() as i32;
    let max_p = hi.max(lo * 1.1).log10().ceil() as i32;
    let mut out = Vec::new();
    for p in min_p..=max_p {
        let v = 10.0_f64.powi(p);
        if v >= lo * 0.99 && v <= hi * 1.01 {
            out.push(v);
        }
    }
    if out.len() < 2 {
        out = vec![lo, hi];
    }
    out
}

fn render_marker(kind: &str, cx: f64, cy: f64, r: f64, fill: &str) -> String {
    match kind {
        "square" => format!(
            r##"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" fill="{fill}" stroke="#FFFFFF" stroke-width="0.9"/>"##,
            cx - r * 0.88,
            cy - r * 0.88,
            r * 1.76,
            r * 1.76
        ),
        "diamond" => format!(
            r##"<polygon points="{:.2},{:.2} {:.2},{:.2} {:.2},{:.2} {:.2},{:.2}" fill="{fill}" stroke="#FFFFFF" stroke-width="0.9"/>"##,
            cx,
            cy - r * 1.2,
            cx + r * 1.2,
            cy,
            cx,
            cy + r * 1.2,
            cx - r * 1.2,
            cy
        ),
        "triangle" => format!(
            r##"<polygon points="{:.2},{:.2} {:.2},{:.2} {:.2},{:.2}" fill="{fill}" stroke="#FFFFFF" stroke-width="0.9"/>"##,
            cx,
            cy - r * 1.2,
            cx + r * 1.15,
            cy + r * 0.95,
            cx - r * 1.15,
            cy + r * 0.95
        ),
        _ => format!(
            r##"<circle cx="{cx:.2}" cy="{cy:.2}" r="{r:.2}" fill="{fill}" stroke="#FFFFFF" stroke-width="0.95"/>"##
        ),
    }
}

// ── Panel Renderers ─────────────────────────────────────────────────────

fn render_worked_contrast(
    shared_label: Option<&str>,
    shared_text: Option<&str>,
    branches: &[ContrastBranch],
    theme: AcademicTheme,
) -> String {
    let series = theme.series();
    let tints = theme.tints();
    let mut html = String::new();
    if let Some(txt) = shared_text {
        let lbl = shared_label.unwrap_or("Input");
        let _ = write!(
            html,
            r#"<div class="ab-input"><span class="ab-input-lbl">{}</span><span class="ab-input-txt">{}</span></div>"#,
            esc_preserve_macros(lbl),
            esc_preserve_macros(txt)
        );
    }
    html.push_str(r#"<div class="ab-branches">"#);
    for br in branches.iter().take(2) {
        let (accent, bg) = match br.role.to_ascii_lowercase().as_str() {
            "ours" | "proposed" | "good" => (series[0], tints[0]),
            "baseline" | "prior" | "fail" | "problem" => (series[2], tints[2]),
            _ => (theme.muted(), theme.zone_bg()),
        };
        let _ = write!(
            html,
            r#"<div class="ab-branch" style="border-left:2.0pt solid {accent};background:{bg};"><div class="ab-br-title" style="color:{accent};">{}</div>"#,
            esc_preserve_macros(&br.title)
        );
        for st in &br.steps {
            let hl = st
                .highlight
                .as_deref()
                .map(|h| {
                    format!(
                        r#" <span class="ab-step-hl" style="color:{accent};">({})</span>"#,
                        esc_preserve_macros(h)
                    )
                })
                .unwrap_or_default();
            let _ = write!(
                html,
                r#"<div class="ab-step"><span class="ab-step-tag">{}</span><span class="ab-step-txt">{}{}</span></div>"#,
                esc_preserve_macros(&st.tag),
                esc_preserve_macros(&st.text),
                hl
            );
        }
        if let Some(out) = br.outcome.as_deref() {
            let _ = write!(
                html,
                r#"<div class="ab-outcome" style="border-top-color:{};color:{accent};">{}</div>"#,
                theme.hairline(),
                esc_preserve_macros(out)
            );
        }
        html.push_str("</div>");
    }
    html.push_str("</div>");
    html
}

#[allow(clippy::too_many_arguments)]
fn render_shift_scatter(
    xlabel: &str,
    ylabel: &str,
    x_min: Option<f64>,
    x_max: Option<f64>,
    y_min: Option<f64>,
    y_max: Option<f64>,
    before_label: Option<&str>,
    after_label: Option<&str>,
    points: &[ShiftPoint],
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let series = theme.series();
    let mut xs: Vec<f64> = points.iter().flat_map(|p| [p.x0, p.x1]).collect();
    let mut ys: Vec<f64> = points.iter().flat_map(|p| [p.y0, p.y1]).collect();
    if xs.is_empty() {
        xs.extend([0.0, 1.0]);
        ys.extend([0.0, 1.0]);
    }
    let lo_x = x_min.unwrap_or_else(|| xs.iter().copied().fold(f64::INFINITY, f64::min) * 0.92);
    let hi_x = x_max.unwrap_or_else(|| xs.iter().copied().fold(f64::NEG_INFINITY, f64::max) * 1.08);
    let lo_y = y_min.unwrap_or_else(|| ys.iter().copied().fold(f64::INFINITY, f64::min) * 0.92);
    let hi_y = y_max.unwrap_or_else(|| ys.iter().copied().fold(f64::NEG_INFINITY, f64::max) * 1.06);

    let pl = 34.0;
    let pr = 10.0;
    let pt = 14.0;
    let pb = 26.0;
    let pw = (vb_w - pl - pr).max(40.0);
    let ph = (vb_h - pt - pb).max(40.0);
    let mx = |x: f64| pl + ((x - lo_x) / (hi_x - lo_x).max(1e-9)).clamp(0.0, 1.0) * pw;
    let my = |y: f64| pt + ph - ((y - lo_y) / (hi_y - lo_y).max(1e-9)).clamp(0.0, 1.0) * ph;

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );
    let _ = write!(
        svg,
        r#"<defs><marker id="sh-arr" viewBox="0 0 8 8" refX="6.5" refY="4" markerWidth="4.8" markerHeight="4.8" orient="auto"><path d="M0,1.2 L6.8,4 L0,6.8 Z" fill="{}"/></marker></defs>"#,
        theme.muted()
    );

    // Subtle gridlines & ticks
    for ty in nice_linear_ticks(lo_y, hi_y, 4) {
        let yy = my(ty);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.55" stroke-dasharray="2.5 2"/>"#,
            pl + pw,
            theme.grid()
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="end">{}</text>"#,
            pl - 4.0,
            yy + 2.3,
            theme.muted(),
            fmt_tick(ty)
        );
    }
    for tx in nice_linear_ticks(lo_x, hi_x, 4) {
        let xx = mx(tx);
        let _ = write!(
            svg,
            r#"<line x1="{xx:.1}" y1="{:.1}" x2="{xx:.1}" y2="{:.1}" stroke="{}" stroke-width="0.7"/>"#,
            pt + ph,
            pt + ph + 3.0,
            theme.ink()
        );
        let _ = write!(
            svg,
            r#"<text x="{xx:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="middle">{}</text>"#,
            pt + ph + 10.5,
            theme.muted(),
            fmt_tick(tx)
        );
    }
    // Open two-spine axes
    let _ = write!(
        svg,
        r#"<path d="M{pl:.1},{pt:.1} V{:.1} H{:.1}" fill="none" stroke="{}" stroke-width="0.85"/>"#,
        pt + ph,
        pl + pw,
        theme.ink()
    );
    let _ = write!(
        svg,
        r#"<text x="{:.1}" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
        pl + pw / 2.0,
        vb_h - 3.0,
        theme.ink(),
        esc_svg(xlabel)
    );
    let _ = write!(
        svg,
        r#"<text x="9.5" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle" transform="rotate(-90 9.5 {:.1})">{}</text>"#,
        pt + ph / 2.0,
        theme.ink(),
        pt + ph / 2.0,
        esc_svg(ylabel)
    );

    // Wrap legend in an HTML flexbox row above the SVG so arbitrary legend lengths NEVER overlap or clip.
    let b_lbl = before_label.unwrap_or("Before");
    let a_lbl = after_label.unwrap_or("After");
    let legend_html = format!(
        r#"<div class="ab-mini-leg" style="margin-top:0;margin-bottom:0.6mm;"><span><span class="ab-sw" style="background:{};border-radius:999px;"></span>{}</span><span><span class="ab-sw" style="background:{};border-radius:999px;"></span>{}</span></div>"#,
        series[2],
        esc_preserve_macros(b_lbl),
        series[0],
        esc_preserve_macros(a_lbl),
    );

    let pt_shift = 8.0;
    let ph_shift = (vb_h - pt_shift - pb).max(40.0);
    let _ = (pt_shift, ph_shift);
    let mut placed_labels: Vec<(f64, f64, f64, f64)> = points
        .iter()
        .flat_map(|p| {
            let (px0, py0, px1, py1) = (mx(p.x0), my(p.y0), mx(p.x1), my(p.y1));
            [
                (px0 - 4.5, py0 - 4.5, px0 + 4.5, py0 + 4.5),
                (px1 - 4.5, py1 - 4.5, px1 + 4.5, py1 + 4.5),
            ]
        })
        .collect();
    for p in points {
        let (x0, y0, x1, y1) = (mx(p.x0), my(p.y0), mx(p.x1), my(p.y1));
        let _ = write!(
            svg,
            r#"<line x1="{x0:.1}" y1="{y0:.1}" x2="{x1:.1}" y2="{y1:.1}" stroke="{}" stroke-width="1.05" marker-end="url(#sh-arr)"/>"#,
            theme.muted()
        );
        svg.push_str(&render_marker("circle", x0, y0, 3.0, series[2]));
        svg.push_str(&render_marker("circle", x1, y1, 3.2, series[0]));
        let est_w = (p.label.chars().count() as f64) * 5.2 + 5.0;
        let est_h = 9.8;
        let candidates = [
            (x0 - est_w * 0.52 - 5.5, y0 + 2.8),
            (x0 + est_w * 0.52 + 5.5, y0 + 2.8),
            (x0 - est_w * 0.52 - 5.5, y0 - 7.5),
            (x0 + est_w * 0.52 + 5.5, y0 - 7.5),
            (x0, y0 + 13.0),
            (x0, y0 - 9.0),
            (x0 - est_w * 0.52 - 5.5, y0 + 11.5),
            (x0 + est_w * 0.52 + 5.5, y0 + 11.5),
            (x1 + est_w * 0.52 + 5.5, y1 + 2.8),
            (x1 - est_w * 0.52 - 5.5, y1 + 2.8),
        ];
        let mut chosen = (x0 - est_w * 0.52 - 5.5, y0 + 2.8);
        let mut best_cost = f64::INFINITY;
        for (idx, (raw_cx, raw_cy)) in candidates.iter().enumerate() {
            let cx = raw_cx.clamp(pl + est_w / 2.0 + 2.0, pl + pw - est_w / 2.0 - 2.0);
            let cy = raw_cy.clamp(pt + 9.5, pt + ph - 2.5);
            let bx0 = cx - est_w / 2.0;
            let by0 = cy - est_h + 1.5;
            let bx1 = cx + est_w / 2.0;
            let by1 = cy + 1.5;
            let mut cost =
                (idx as f64) * 1.2 + (cx - raw_cx).abs() * 2.0 + (cy - raw_cy).abs() * 2.0;
            for &(ox0, oy0, ox1, oy1) in &placed_labels {
                let iw = (bx1.min(ox1) - bx0.max(ox0)).max(0.0);
                let ih = (by1.min(oy1) - by0.max(oy0)).max(0.0);
                if iw > 0.0 && ih > 0.0 {
                    cost += 250.0 + iw * ih * 6.0;
                }
            }
            if cost < best_cost {
                best_cost = cost;
                chosen = (cx, cy);
            }
        }
        let (lx, ly) = chosen;
        placed_labels.push((
            lx - est_w / 2.0,
            ly - est_h + 1.5,
            lx + est_w / 2.0,
            ly + 1.5,
        ));
        let _ = write!(
            svg,
            r##"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="1.2" fill="#FFFFFF" fill-opacity="0.88"/><text x="{lx:.1}" y="{ly:.1}" font-size="8.3" font-weight="600" fill="{}" text-anchor="middle">{}</text>"##,
            lx - est_w / 2.0,
            ly - est_h + 2.0,
            est_w,
            est_h,
            theme.ink(),
            esc_svg(&p.label)
        );
    }
    svg.push_str("</svg>");
    format!(
        r#"<div style="display:flex;flex-direction:column;height:100%;min-height:0;">{legend_html}<div style="flex:1;min-height:0;">{svg}</div></div>"#
    )
}

#[allow(clippy::too_many_arguments)]
fn render_token_mask_grid(
    query_label: Option<&str>,
    tokens: &[TokenScoreCell],
    threshold_label: Option<&str>,
    threshold_fraction: Option<f64>,
    mask_title: Option<&str>,
    mask_rows: &[Vec<u8>],
    mask_legend: &[String],
    memory_title: Option<&str>,
    memory_segments: &[MemoryStripSegment],
    equation_latex: Option<&str>,
    theme: AcademicTheme,
) -> String {
    let series = theme.series();
    let tints = theme.tints();
    let mut html = String::new();
    html.push_str(r#"<div class="ab-mech-col">"#);

    if let Some(ql) = query_label {
        let _ = write!(
            html,
            r#"<div class="ab-qbar">{}</div>"#,
            esc_preserve_macros(ql)
        );
    }

    // 1. Token / Posting-list proportional bars with threshold cutoff line
    if !tokens.is_empty() {
        let n = tokens.len();
        let vw = 210.0;
        let vh = 68.0;
        let pad_l = 6.0;
        let pad_r = 6.0;
        let bar_top = 8.0;
        let bar_h = 34.0;
        let slot_w = (vw - pad_l - pad_r) / (n as f64);
        let bw = (slot_w * 0.62).clamp(12.0, 34.0);

        let mut svg = format!(
            r#"<svg viewBox="0 0 {vw:.1} {vh:.1}" width="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
        );
        // Baseline
        let base_y = bar_top + bar_h;
        let _ = write!(
            svg,
            r#"<line x1="{pad_l:.1}" y1="{base_y:.1}" x2="{:.1}" y2="{base_y:.1}" stroke="{}" stroke-width="0.7"/>"#,
            vw - pad_r,
            theme.ink()
        );
        for (i, tok) in tokens.iter().enumerate() {
            let cx = pad_l + slot_w * (i as f64 + 0.5);
            let h = (tok.magnitude.clamp(0.06, 1.0)) * bar_h;
            let y = base_y - h;
            let (fill, stroke, txt_c) = match tok.state.to_ascii_lowercase().as_str() {
                "prune" | "evict" | "drop" => (tints[2], series[2], series[2]),
                "anchor" | "ours" => (series[0], series[0], series[0]),
                _ => (series[1], series[1], series[1]),
            };
            let dash = if matches!(
                tok.state.to_ascii_lowercase().as_str(),
                "prune" | "evict" | "drop"
            ) {
                r#" stroke-dasharray="2.5 1.5""#
            } else {
                ""
            };
            let _ = write!(
                svg,
                r#"<rect x="{:.1}" y="{y:.1}" width="{bw:.1}" height="{h:.1}" rx="1.2" fill="{fill}" stroke="{stroke}" stroke-width="0.9"{dash}/>"#,
                cx - bw / 2.0
            );
            let _ = write!(
                svg,
                r#"<text x="{cx:.1}" y="{:.1}" font-size="8.3" font-weight="600" fill="{txt_c}" text-anchor="middle">{}</text>"#,
                (y - 2.2).max(6.2),
                esc_svg(&tok.metric_label)
            );
            let _ = write!(
                svg,
                r#"<text x="{cx:.1}" y="{:.1}" font-size="8.9" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
                base_y + 10.5,
                theme.ink(),
                esc_svg(&tok.token)
            );
            let state_tag = match tok.state.to_ascii_lowercase().as_str() {
                "prune" | "evict" | "drop" => "pruned",
                "anchor" => "anchor",
                _ => "kept",
            };
            let _ = write!(
                svg,
                r#"<text x="{cx:.1}" y="{:.1}" font-size="8.0" fill="{txt_c}" text-anchor="middle">{state_tag}</text>"#,
                base_y + 19.0
            );
        }
        if let Some(tf) = threshold_fraction {
            let ty = base_y - tf.clamp(0.1, 0.92) * bar_h;
            let _ = write!(
                svg,
                r#"<line x1="{pad_l:.1}" y1="{ty:.1}" x2="{:.1}" y2="{ty:.1}" stroke="{}" stroke-width="0.95" stroke-dasharray="3.5 2"/>"#,
                vw - pad_r,
                series[0]
            );
            if let Some(tl) = threshold_label {
                // Place cutoff label over the shortest/pruned bar slot so it never overlaps a tall bar.
                let best_slot = tokens
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        a.magnitude
                            .partial_cmp(&b.magnitude)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(tokens.len().saturating_sub(1));
                let est_w = (tl.chars().count() as f64) * 4.8 + 6.0;
                let tx = (pad_l + slot_w * (best_slot as f64 + 0.5))
                    .clamp(pad_l + est_w / 2.0 + 1.0, vw - pad_r - est_w / 2.0 - 1.0);
                let _ = write!(
                    svg,
                    r##"<rect x="{:.1}" y="{:.1}" width="{est_w:.1}" height="9.8" rx="1.5" fill="#FFFFFF" fill-opacity="0.92"/><text x="{tx:.1}" y="{:.1}" font-size="8.2" font-weight="700" fill="{}" text-anchor="middle">{}</text>"##,
                    tx - est_w / 2.0,
                    ty - 10.6,
                    ty - 2.6,
                    series[0],
                    esc_svg(tl)
                );
            }
        }
        svg.push_str("</svg>");
        html.push_str(&svg);
    }

    // 2. Authentic LaTeX equation strip (if supplied)
    if let Some(eq) = equation_latex {
        let _ = write!(
            html,
            r#"<div class="ab-eq-strip">{{{{MATH:{eq}|8.2|{}}}}}</div>"#,
            theme.ink()
        );
    }

    // 3. Optional 2D sparse mask / block grid (inspired by ACL 2025 Best Paper NSA Fig 2)
    if !mask_rows.is_empty() {
        let nrows = mask_rows.len();
        let ncols = mask_rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
        let cell = (180.0 / (ncols as f64)).clamp(4.0, 12.0);
        let gw = cell * (ncols as f64) + 2.0;
        let gh = cell * (nrows as f64) + 2.0;
        if let Some(mt) = mask_title {
            let _ = write!(
                html,
                r#"<div class="ab-subhdr">{}</div>"#,
                esc_preserve_macros(mt)
            );
        }
        let mut svg = format!(
            r#"<svg viewBox="0 0 {gw:.1} {gh:.1}" width="100%" style="display:block;max-height:24mm;" xmlns="http://www.w3.org/2000/svg">"#
        );
        for (r, row) in mask_rows.iter().enumerate() {
            for (c, &val) in row.iter().enumerate() {
                let fill = match val {
                    1 => series[1],
                    2 => tints[2],
                    3 => series[0],
                    _ => "#FFFFFF",
                };
                let _ = write!(
                    svg,
                    r#"<rect x="{:.2}" y="{:.2}" width="{:.2}" height="{:.2}" fill="{fill}" stroke="{}" stroke-width="0.4"/>"#,
                    1.0 + (c as f64) * cell,
                    1.0 + (r as f64) * cell,
                    cell,
                    cell,
                    theme.hairline()
                );
            }
        }
        svg.push_str("</svg>");
        html.push_str(&svg);
        if !mask_legend.is_empty() {
            let fallback_swatches = [series[1], tints[2], series[0], "#FFFFFF"];
            html.push_str(r#"<div class="ab-mini-leg">"#);
            for (idx, lbl) in mask_legend.iter().take(4).enumerate() {
                let low = lbl.to_ascii_lowercase();
                let swatch =
                    if low.contains("anchor") || low.contains("ours") || low.contains("primary") {
                        series[0]
                    } else if low.contains("prune")
                        || low.contains("evict")
                        || low.contains("drop")
                        || low.contains("mask")
                    {
                        tints[2]
                    } else if low.contains("keep")
                        || low.contains("kept")
                        || low.contains("active")
                        || low.contains("select")
                    {
                        series[1]
                    } else if low.contains("empty") || low.contains("zero") || low.contains("idle")
                    {
                        "#FFFFFF"
                    } else {
                        fallback_swatches[idx]
                    };
                let _ = write!(
                    html,
                    r#"<span><span class="ab-sw" style="background:{swatch};border:0.5pt solid {};"></span>{}</span>"#,
                    theme.hairline(),
                    esc_preserve_macros(lbl)
                );
            }
            html.push_str("</div>");
        }
    }

    // 4. Optional proportional byte / memory strip
    if !memory_segments.is_empty() {
        if let Some(mt) = memory_title {
            let _ = write!(
                html,
                r#"<div class="ab-subhdr">{}</div>"#,
                esc_preserve_macros(mt)
            );
        }
        let total: f64 = memory_segments
            .iter()
            .map(|s| s.bytes.max(1.0))
            .sum::<f64>()
            .max(1.0);
        html.push_str(r#"<div class="ab-mem-strip">"#);
        for seg in memory_segments {
            let pct = (seg.bytes.max(1.0) / total) * 100.0;
            let (bg, bd, fg) = match seg.tone.to_ascii_lowercase().as_str() {
                "primary" | "ours" => (tints[0], series[0], series[0]),
                "secondary" => (tints[1], series[1], series[1]),
                "accent" => (tints[4], series[4], series[4]),
                _ => (theme.zone_bg(), theme.hairline(), theme.muted()),
            };
            let _ = write!(
                html,
                r#"<div class="ab-mem-seg" style="flex:{pct:.2};background:{bg};border-color:{bd};color:{fg};"><div class="ab-mem-l">{}</div><div class="ab-mem-s">{}</div></div>"#,
                esc_preserve_macros(&seg.label),
                esc_preserve_macros(&seg.size_label)
            );
        }
        html.push_str("</div>");
    }

    html.push_str("</div>");
    html
}

fn render_equation_contrast(
    items: &[EquationVariant],
    takeaway: Option<&str>,
    theme: AcademicTheme,
) -> String {
    let series = theme.series();
    let tints = theme.tints();
    let mut html = String::from(r#"<div class="ab-eq-contrast">"#);
    for item in items {
        let (bd, bg, name_c) = if item.is_ours {
            (series[0], tints[0], series[0])
        } else {
            (theme.hairline(), "#FFFFFF", theme.muted())
        };
        let note_html = item
            .note
            .as_deref()
            .map(|n| {
                format!(
                    r#"<div class="ab-eq-note">{}</div>"#,
                    esc_preserve_macros(n)
                )
            })
            .unwrap_or_default();
        let _ = write!(
            html,
            r#"<div class="ab-eq-card" style="border-color:{bd};background:{bg};"><div class="ab-eq-name" style="color:{name_c};">{}</div><div class="ab-eq-math">{{{{MATH:{}|8.8|{}}}}}</div>{note_html}</div>"#,
            esc_preserve_macros(&item.name),
            item.latex,
            theme.ink()
        );
    }
    if let Some(tk) = takeaway {
        let _ = write!(
            html,
            r#"<div class="ab-eq-takeaway">{}</div>"#,
            esc_preserve_macros(tk)
        );
    }
    html.push_str("</div>");
    html
}

fn render_phase_curve(
    xlabel: &str,
    ylabel: &str,
    x_ticks: &[String],
    regimes: &[PhaseRegimeBand],
    curves: &[AnalyticalCurve],
    vlines: &[VerticalMarker],
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let series = theme.series();
    let tints = theme.tints();
    let pl = 28.0;
    let pr = 10.0;
    let pt = 8.0;
    let pb = 24.0;
    let pw = (vb_w - pl - pr).max(40.0);
    let ph = (vb_h - pt - pb).max(40.0);
    let mx = |u: f64| pl + u.clamp(0.0, 1.0) * pw;
    let my = |v: f64| pt + ph - v.clamp(0.0, 1.0) * ph;

    // Clean HTML flexbox legend above the SVG so curve names NEVER clip at right edge or collide with regime bands.
    let mut legend_html = String::new();
    if !curves.is_empty() {
        legend_html
            .push_str(r#"<div class="ab-mini-leg" style="margin-top:0;margin-bottom:0.6mm;">"#);
        for c in curves.iter().take(4) {
            let col = series[c.color_idx % series.len()];
            let border = if c.dashed { "dashed" } else { "solid" };
            let _ = write!(
                legend_html,
                r#"<span style="color:{col};font-weight:600;"><span style="display:inline-block;width:3.2mm;border-top:1.4pt {border} {col};vertical-align:middle;margin-right:0.8mm;"></span>{}</span>"#,
                esc_preserve_macros(&c.name)
            );
        }
        legend_html.push_str("</div>");
    }

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );
    // Shaded regime bands
    for band in regimes {
        let bx0 = mx(band.x0);
        let bx1 = mx(band.x1);
        let (fill, lbl_c) = match band.tone.to_ascii_lowercase().as_str() {
            "good" | "ours" => (tints[1], series[1]),
            "bad" | "fail" => (tints[2], series[2]),
            _ => (theme.zone_bg(), theme.muted()),
        };
        let _ = write!(
            svg,
            r#"<rect x="{bx0:.1}" y="{pt:.1}" width="{:.1}" height="{ph:.1}" fill="{fill}"/>"#,
            (bx1 - bx0).max(1.0)
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.3" font-style="italic" font-weight="600" fill="{lbl_c}" text-anchor="middle">{}</text>"#,
            (bx0 + bx1) / 2.0,
            pt + 11.0,
            esc_svg(&band.label)
        );
    }
    // Smooth curves (drawn before threshold pill so threshold pill reads cleanly on top)
    for c in curves {
        if c.points.len() < 2 {
            continue;
        }
        let col = series[c.color_idx % series.len()];
        let dash = if c.dashed {
            r#" stroke-dasharray="4 2.2""#
        } else {
            ""
        };
        let d: String = c
            .points
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                let cmd = if i == 0 { "M" } else { "L" };
                format!("{cmd}{:.1},{:.1}", mx(x), my(y))
            })
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(
            svg,
            r#"<path d="{d}" fill="none" stroke="{col}" stroke-width="1.65" stroke-linejoin="round" stroke-linecap="round"{dash}/>"#
        );
    }
    // Vertical threshold markers with white-halo pill positioned cleanly in open mid-region.
    for vl in vlines {
        let xx = mx(vl.x);
        let _ = write!(
            svg,
            r#"<line x1="{xx:.1}" y1="{pt:.1}" x2="{xx:.1}" y2="{:.1}" stroke="{}" stroke-width="0.85" stroke-dasharray="3 2"/>"#,
            pt + ph,
            theme.muted()
        );
        let pill_w = (vl.label.chars().count() as f64) * 4.8 + 7.0;
        let pill_x = (xx + 3.0).min(pl + pw - pill_w - 2.0);
        let pill_y = pt + ph * 0.64;
        let _ = write!(
            svg,
            r##"<rect x="{pill_x:.1}" y="{:.1}" width="{pill_w:.1}" height="10.5" rx="1.6" fill="#FFFFFF" fill-opacity="0.92" stroke="{}" stroke-width="0.45"/><text x="{:.1}" y="{:.1}" font-size="8.2" font-weight="600" fill="{}" text-anchor="middle">{}</text>"##,
            pill_y - 8.2,
            theme.hairline(),
            pill_x + pill_w / 2.0,
            pill_y,
            theme.ink(),
            esc_svg(&vl.label)
        );
    }
    // Open spines + labels
    let _ = write!(
        svg,
        r#"<path d="M{pl:.1},{pt:.1} V{:.1} H{:.1}" fill="none" stroke="{}" stroke-width="0.85"/>"#,
        pt + ph,
        pl + pw,
        theme.ink()
    );
    if !x_ticks.is_empty() {
        let denom = (x_ticks.len().saturating_sub(1)).max(1) as f64;
        for (i, t) in x_ticks.iter().enumerate() {
            let xx = mx((i as f64) / denom);
            let _ = write!(
                svg,
                r#"<text x="{xx:.1}" y="{:.1}" font-size="8.4" fill="{}" text-anchor="middle">{}</text>"#,
                pt + ph + 9.5,
                theme.muted(),
                esc_svg(t)
            );
        }
    }
    let _ = write!(
        svg,
        r#"<text x="{:.1}" y="{:.1}" font-size="9.0" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
        pl + pw / 2.0,
        vb_h - 3.0,
        theme.ink(),
        esc_svg(xlabel)
    );
    let _ = write!(
        svg,
        r#"<text x="9.0" y="{:.1}" font-size="9.0" font-weight="600" fill="{}" text-anchor="middle" transform="rotate(-90 9.0 {:.1})">{}</text>"#,
        pt + ph / 2.0,
        theme.ink(),
        pt + ph / 2.0,
        esc_svg(ylabel)
    );
    svg.push_str("</svg>");
    format!(
        r#"<div style="display:flex;flex-direction:column;height:100%;min-height:0;">{legend_html}<div style="flex:1;min-height:0;">{svg}</div></div>"#
    )
}

fn render_architecture_schematic(
    horizontal: bool,
    stages: &[ArchStage],
    legend: &[ArchLegendItem],
    theme: AcademicTheme,
) -> String {
    let series = theme.series();
    let tints = theme.tints();
    let dir_cls = if horizontal {
        "ab-arch-row"
    } else {
        "ab-arch-col"
    };
    let mut html = format!(r#"<div class="ab-arch-wrap"><div class="{dir_cls}">"#);
    for (idx, st) in stages.iter().enumerate() {
        if idx > 0 {
            let edge = st
                .edge_from_prev
                .as_deref()
                .map(|e| {
                    format!(
                        r#"<span class="ab-edge-txt">{}</span>"#,
                        esc_preserve_macros(e)
                    )
                })
                .unwrap_or_default();
            if horizontal {
                let _ = write!(
                    html,
                    r#"<div class="ab-conn-h">{edge}<svg viewBox="0 0 18 10" width="14" height="8"><path d="M1,5 H13 M10,2.2 L16,5 L10,7.8" fill="none" stroke="{}" stroke-width="1.2"/></svg></div>"#,
                    theme.ink()
                );
            } else {
                let _ = write!(
                    html,
                    r#"<div class="ab-conn-v"><svg viewBox="0 0 12 14" width="10" height="10"><path d="M6,0 V10 M3,7.5 L6,12.5 L9,7.5" fill="none" stroke="{}" stroke-width="1.2"/></svg>{edge}</div>"#,
                    theme.ink()
                );
            }
        }
        let grp_hdr = st
            .group_label
            .as_deref()
            .map(|g| {
                format!(
                    r#"<div class="ab-grp-lbl">{}</div>"#,
                    esc_preserve_macros(g)
                )
            })
            .unwrap_or_default();
        let has_group = st.group_label.is_some();
        let grp_cls = if has_group {
            "ab-stage-grp"
        } else {
            "ab-stage-plain"
        };
        let _ = write!(
            html,
            r#"<div class="{grp_cls}">{grp_hdr}<div class="ab-stage-nodes">"#
        );
        for node in &st.nodes {
            let (bg, bd, fg) = match node.role.to_ascii_lowercase().as_str() {
                "novel" | "ours" | "primary" => (tints[0], series[0], series[0]),
                "secondary" | "teal" => (tints[1], series[1], series[1]),
                "accent" | "gate" => (tints[3], series[3], series[3]),
                "muted" | "frozen" => (theme.zone_bg(), theme.hairline(), theme.muted()),
                _ => ("#FFFFFF", theme.ink(), theme.ink()),
            };
            let shape_cls = match node.shape.to_ascii_lowercase().as_str() {
                "operator" => "ab-node ab-node-op",
                "trapezoid" => "ab-node ab-node-trap",
                "gate" => "ab-node ab-node-gate",
                "storage" => "ab-node ab-node-store",
                _ => "ab-node",
            };
            let sub = node
                .subtitle
                .as_deref()
                .map(|s| {
                    format!(
                        r#"<div class="ab-node-sub">{}</div>"#,
                        esc_preserve_macros(s)
                    )
                })
                .unwrap_or_default();
            let _ = write!(
                html,
                r#"<div class="{shape_cls}" style="background:{bg};border-color:{bd};"><div class="ab-node-t" style="color:{fg};">{}</div>{sub}</div>"#,
                esc_preserve_macros(&node.title)
            );
        }
        html.push_str("</div></div>");
    }
    html.push_str("</div>");
    if !legend.is_empty() {
        html.push_str(r#"<div class="ab-mini-leg">"#);
        for item in legend {
            let (bg, bd) = match item.role.to_ascii_lowercase().as_str() {
                "novel" | "ours" | "primary" => (tints[0], series[0]),
                "secondary" => (tints[1], series[1]),
                "accent" | "gate" => (tints[3], series[3]),
                _ => ("#FFFFFF", theme.ink()),
            };
            let _ = write!(
                html,
                r#"<span><span class="ab-sw" style="background:{bg};border:0.7pt solid {bd};"></span>{}</span>"#,
                esc_preserve_macros(&item.label)
            );
        }
        html.push_str("</div>");
    }
    html.push_str("</div>");
    html
}

#[allow(clippy::too_many_arguments)]
fn render_line_chart(
    xlabel: &str,
    ylabel: &str,
    log_x: bool,
    log_y: bool,
    x_tick_labels: &[(f64, String)],
    y_min: Option<f64>,
    y_max: Option<f64>,
    baseline_y: Option<f64>,
    baseline_label: Option<&str>,
    shade_between: Option<[usize; 2]>,
    series_list: &[PlotSeries],
    secondary_ylabel: Option<&str>,
    secondary_log_y: bool,
    secondary_series: Option<&PlotSeries>,
    callouts: &[PointCallout],
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let pal = theme.series();
    let tints = theme.tints();
    let markers = ["circle", "square", "triangle", "diamond"];

    let mut all_x: Vec<f64> = series_list
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.x))
        .collect();
    if let Some(sec) = secondary_series {
        all_x.extend(sec.points.iter().map(|p| p.x));
    }
    let all_y: Vec<f64> = series_list
        .iter()
        .flat_map(|s| {
            s.points.iter().flat_map(|p| {
                let e = p.err.unwrap_or(0.0);
                [p.y - e, p.y + e]
            })
        })
        .chain(baseline_y)
        .collect();
    if all_x.is_empty() || all_y.is_empty() {
        return String::new();
    }
    let raw_x0 = all_x.iter().copied().fold(f64::INFINITY, f64::min);
    let raw_x1 = all_x.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let raw_y0 = all_y.iter().copied().fold(f64::INFINITY, f64::min);
    let raw_y1 = all_y.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    let (x0, x1) = if log_x {
        (raw_x0.max(1e-6), raw_x1.max(raw_x0 * 1.2))
    } else {
        let pad = (raw_x1 - raw_x0).max(1e-6) * 0.04;
        (raw_x0 - pad, raw_x1 + pad)
    };
    let (y0, y1) = if log_y {
        (
            y_min.unwrap_or_else(|| raw_y0.max(1e-6) * 0.8),
            y_max.unwrap_or(raw_y1 * 1.25),
        )
    } else {
        let span = (raw_y1 - raw_y0).max(1e-6);
        let lo = y_min.unwrap_or(if (0.0..0.12).contains(&raw_y0) {
            0.0
        } else {
            raw_y0 - span * 0.08
        });
        let hi = y_max.unwrap_or_else(|| {
            let candidate = raw_y1 + span * 0.10;
            if raw_y1 <= 1.0 && raw_y0 >= 0.0 {
                candidate.min(1.02)
            } else {
                candidate
            }
        });
        (lo, hi)
    };

    let has_sec = secondary_series.is_some();
    let pl = 34.0;
    let pr = if has_sec { 36.0 } else { 10.0 };
    let leg_rows = if series_list.len() + usize::from(has_sec) > 3 {
        2.0
    } else {
        1.0
    };
    let pt = 6.0 + leg_rows * 11.5;
    let pb = 25.0;
    let pw = (vb_w - pl - pr).max(50.0);
    let ph = (vb_h - pt - pb).max(40.0);

    let tx = |x: f64| -> f64 {
        let u = if log_x {
            let a = x0.max(1e-9).log10();
            let b = x1.max(x0 * 1.01).log10();
            (x.max(1e-9).log10() - a) / (b - a).max(1e-9)
        } else {
            (x - x0) / (x1 - x0).max(1e-9)
        };
        pl + u.clamp(0.0, 1.0) * pw
    };
    let ty = |y: f64| -> f64 {
        let v = if log_y {
            let a = y0.max(1e-9).log10();
            let b = y1.max(y0 * 1.01).log10();
            (y.max(1e-9).log10() - a) / (b - a).max(1e-9)
        } else {
            (y - y0) / (y1 - y0).max(1e-9)
        };
        pt + ph - v.clamp(0.0, 1.0) * ph
    };

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );

    // Top borderless horizontal legend
    let mut leg_items: Vec<(String, &str, bool, &str)> = series_list
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let c = pal[s.color_idx.unwrap_or(i) % pal.len()];
            let mk = s.marker.as_deref().unwrap_or(markers[i % markers.len()]);
            (s.name.clone(), c, s.dashed, mk)
        })
        .collect();
    if let Some(sec) = secondary_series {
        let c = pal[sec.color_idx.unwrap_or(2) % pal.len()];
        leg_items.push((sec.name.clone(), c, true, "triangle"));
    }
    let per_row = if leg_items.len() > 3 {
        leg_items.len().div_ceil(2)
    } else {
        leg_items.len().max(1)
    };
    let item_w = (pw / (per_row as f64)).max(38.0);
    for (idx, (name, col, dashed, mk)) in leg_items.iter().enumerate() {
        let r = idx / per_row;
        let c_idx = idx % per_row;
        let lx = pl + (c_idx as f64) * item_w;
        let ly = 7.5 + (r as f64) * 11.0;
        let dash = if *dashed {
            r#" stroke-dasharray="3 1.8""#
        } else {
            ""
        };
        let _ = write!(
            svg,
            r#"<line x1="{lx:.1}" y1="{ly:.1}" x2="{:.1}" y2="{ly:.1}" stroke="{col}" stroke-width="1.5"{dash}/>"#,
            lx + 11.0
        );
        svg.push_str(&render_marker(mk, lx + 5.5, ly, 2.3, col));
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.5" fill="{}">{}</text>"#,
            lx + 14.0,
            ly + 2.2,
            theme.ink(),
            esc_svg(name)
        );
    }

    // Horizontal gridlines & y ticks
    let y_ticks = if log_y {
        log_ticks(y0, y1)
    } else {
        nice_linear_ticks(y0, y1, 5)
    };
    for yv in y_ticks {
        let yy = ty(yv);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.55" stroke-dasharray="2.5 2"/>"#,
            pl + pw,
            theme.grid()
        );
        let _ = write!(
            svg,
            r#"<line x1="{:.1}" y1="{yy:.1}" x2="{pl:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.7"/>"#,
            pl - 2.6,
            theme.ink()
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="end">{}</text>"#,
            pl - 4.2,
            yy + 2.3,
            theme.muted(),
            fmt_tick(yv)
        );
    }

    // X ticks
    let x_pairs: Vec<(f64, String)> = if !x_tick_labels.is_empty() {
        x_tick_labels.to_vec()
    } else if log_x {
        log_ticks(x0, x1)
            .into_iter()
            .map(|v| (v, fmt_tick(v)))
            .collect()
    } else {
        nice_linear_ticks(x0, x1, 5)
            .into_iter()
            .map(|v| (v, fmt_tick(v)))
            .collect()
    };
    for (xv, lbl) in &x_pairs {
        let xx = tx(*xv);
        let _ = write!(
            svg,
            r#"<line x1="{xx:.1}" y1="{:.1}" x2="{xx:.1}" y2="{:.1}" stroke="{}" stroke-width="0.7"/>"#,
            pt + ph,
            pt + ph + 2.8,
            theme.ink()
        );
        let _ = write!(
            svg,
            r#"<text x="{xx:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="middle">{}</text>"#,
            pt + ph + 10.5,
            theme.muted(),
            esc_svg(lbl)
        );
    }

    // Optional shaded lift band between two curves
    if let Some([ia, ib]) = shade_between {
        if let (Some(sa), Some(sb)) = (series_list.get(ia), series_list.get(ib)) {
            if sa.points.len() >= 2 && sb.points.len() >= 2 {
                let mut poly = String::new();
                for p in &sa.points {
                    let _ = write!(poly, "{:.1},{:.1} ", tx(p.x), ty(p.y));
                }
                for p in sb.points.iter().rev() {
                    let _ = write!(poly, "{:.1},{:.1} ", tx(p.x), ty(p.y));
                }
                let fill = tints[sa.color_idx.unwrap_or(ia) % tints.len()];
                let _ = write!(
                    svg,
                    r#"<polygon points="{}" fill="{fill}" fill-opacity="0.75"/>"#,
                    poly.trim()
                );
            }
        }
    }

    // Optional baseline reference (place label cleanly below line if curves crowd above it)
    if let Some(by) = baseline_y {
        let yy = ty(by);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.9" stroke-dasharray="4 2.5"/>"#,
            pl + pw,
            theme.muted()
        );
        if let Some(bl) = baseline_label {
            // Choose horizontal slot (left / middle / right) with maximum clearance from all plotted points.
            let slots = [
                (pl + pw * 0.52, "middle"),
                (pl + pw - 4.0, "end"),
                (pl + 4.0, "start"),
            ];
            let mut best_slot = (pl + pw * 0.52, yy + 9.2, "middle");
            let mut best_dist = -1.0f64;
            for (sx, anchor) in slots {
                for dy in [9.2f64, -3.2f64] {
                    let sy = (yy + dy).clamp(pt + 9.0, pt + ph - 3.0);
                    let min_d = series_list
                        .iter()
                        .flat_map(|s| s.points.iter())
                        .map(|p| {
                            let dx = tx(p.x) - sx;
                            let dy_p = ty(p.y) - sy;
                            (dx * dx + dy_p * dy_p).sqrt()
                        })
                        .fold(f64::INFINITY, f64::min);
                    if min_d > best_dist {
                        best_dist = min_d;
                        best_slot = (sx, sy, anchor);
                    }
                }
            }
            let (lx, ly, anchor) = best_slot;
            let _ = write!(
                svg,
                r#"<text x="{lx:.1}" y="{ly:.1}" font-size="8.2" fill="{}" text-anchor="{anchor}">{}</text>"#,
                theme.muted(),
                esc_svg(bl)
            );
        }
    }

    // Primary series curves + CI ribbons + white-halo markers
    for (i, s) in series_list.iter().enumerate() {
        if s.points.is_empty() {
            continue;
        }
        let col = pal[s.color_idx.unwrap_or(i) % pal.len()];
        let mk = s.marker.as_deref().unwrap_or(markers[i % markers.len()]);
        let sw = if s.is_ours { 1.9 } else { 1.35 };
        let dash = if s.dashed {
            r#" stroke-dasharray="4 2.2""#
        } else {
            ""
        };
        if s.points.iter().any(|p| p.err.is_some_and(|e| e > 0.0)) && s.points.len() >= 2 {
            let mut band = String::new();
            for p in &s.points {
                let e = p.err.unwrap_or(0.0);
                let _ = write!(band, "{:.1},{:.1} ", tx(p.x), ty(p.y + e));
            }
            for p in s.points.iter().rev() {
                let e = p.err.unwrap_or(0.0);
                let _ = write!(band, "{:.1},{:.1} ", tx(p.x), ty(p.y - e));
            }
            let _ = write!(
                svg,
                r#"<polygon points="{}" fill="{col}" fill-opacity="0.14"/>"#,
                band.trim()
            );
        }
        let d: String = s
            .points
            .iter()
            .enumerate()
            .map(|(k, p)| {
                let cmd = if k == 0 { "M" } else { "L" };
                format!("{cmd}{:.1},{:.1}", tx(p.x), ty(p.y))
            })
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(
            svg,
            r#"<path d="{d}" fill="none" stroke="{col}" stroke-width="{sw:.2}" stroke-linejoin="round" stroke-linecap="round"{dash}/>"#
        );
        let r = if s.is_ours { 3.1 } else { 2.6 };
        for p in &s.points {
            svg.push_str(&render_marker(mk, tx(p.x), ty(p.y), r, col));
        }
    }

    // Optional secondary right y-axis series
    if let Some(sec) = secondary_series {
        if !sec.points.is_empty() {
            let col = pal[sec.color_idx.unwrap_or(2) % pal.len()];
            let sy0 = sec
                .points
                .iter()
                .map(|p| p.y)
                .fold(f64::INFINITY, f64::min)
                .max(if secondary_log_y {
                    1e-6
                } else {
                    f64::NEG_INFINITY
                });
            let sy1 = sec
                .points
                .iter()
                .map(|p| p.y)
                .fold(f64::NEG_INFINITY, f64::max);
            let (s_lo, s_hi) = if secondary_log_y {
                (
                    10.0_f64.powf(sy0.log10().floor()),
                    10.0_f64.powf(sy1.log10().ceil()),
                )
            } else {
                (sy0 * 0.9, sy1 * 1.1)
            };
            let sty = |y: f64| -> f64 {
                let v = if secondary_log_y {
                    (y.max(1e-9).log10() - s_lo.max(1e-9).log10())
                        / (s_hi.max(s_lo * 1.01).log10() - s_lo.max(1e-9).log10()).max(1e-9)
                } else {
                    (y - s_lo) / (s_hi - s_lo).max(1e-9)
                };
                pt + ph - v.clamp(0.0, 1.0) * ph
            };
            let d: String = sec
                .points
                .iter()
                .enumerate()
                .map(|(k, p)| {
                    let cmd = if k == 0 { "M" } else { "L" };
                    format!("{cmd}{:.1},{:.1}", tx(p.x), sty(p.y))
                })
                .collect::<Vec<_>>()
                .join(" ");
            let _ = write!(
                svg,
                r#"<path d="{d}" fill="none" stroke="{col}" stroke-width="1.3" stroke-dasharray="4 2.2"/>"#
            );
            for p in &sec.points {
                svg.push_str(&render_marker("triangle", tx(p.x), sty(p.y), 2.5, col));
            }
            let rx = pl + pw;
            let _ = write!(
                svg,
                r#"<line x1="{rx:.1}" y1="{pt:.1}" x2="{rx:.1}" y2="{:.1}" stroke="{col}" stroke-width="0.75"/>"#,
                pt + ph
            );
            let st_ticks = if secondary_log_y {
                log_ticks(s_lo, s_hi)
            } else {
                nice_linear_ticks(s_lo, s_hi, 4)
            };
            for tv in st_ticks {
                let yy = sty(tv);
                let _ = write!(
                    svg,
                    r#"<text x="{:.1}" y="{:.1}" font-size="8.3" fill="{col}">{}</text>"#,
                    rx + 3.5,
                    yy + 2.2,
                    fmt_tick(tv)
                );
            }
            if let Some(syl) = secondary_ylabel {
                let _ = write!(
                    svg,
                    r#"<text x="{:.1}" y="{:.1}" font-size="8.8" font-weight="600" fill="{col}" text-anchor="middle" transform="rotate(90 {:.1} {:.1})">{}</text>"#,
                    vb_w - 6.0,
                    pt + ph / 2.0,
                    vb_w - 6.0,
                    pt + ph / 2.0,
                    esc_svg(syl)
                );
            }
        }
    }

    // Crisp direct text callouts (NO thick borders, NO crossing arrows!)
    for co in callouts {
        let col = pal[co.color_idx % pal.len()];
        let cx = (tx(co.x) + co.dx_px).clamp(pl + 16.0, pl + pw - 16.0);
        let cy = (ty(co.y) + co.dy_px).clamp(pt + 9.0, pt + ph - 4.0);
        let _ = write!(
            svg,
            r#"<text x="{cx:.1}" y="{cy:.1}" font-size="8.6" font-weight="700" fill="{col}" text-anchor="middle">{}</text>"#,
            esc_svg(&co.text)
        );
    }

    // Open two-spine axes + axis titles
    let _ = write!(
        svg,
        r#"<path d="M{pl:.1},{pt:.1} V{:.1} H{:.1}" fill="none" stroke="{}" stroke-width="0.85"/>"#,
        pt + ph,
        pl + pw,
        theme.ink()
    );
    let _ = write!(
        svg,
        r#"<text x="{:.1}" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
        pl + pw / 2.0,
        vb_h - 3.0,
        theme.ink(),
        esc_svg(xlabel)
    );
    let _ = write!(
        svg,
        r#"<text x="9.5" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle" transform="rotate(-90 9.5 {:.1})">{}</text>"#,
        pt + ph / 2.0,
        theme.ink(),
        pt + ph / 2.0,
        esc_svg(ylabel)
    );
    svg.push_str("</svg>");
    svg
}

#[allow(clippy::too_many_arguments)]
fn render_bar_chart(
    ylabel: &str,
    categories: &[String],
    y_min: Option<f64>,
    y_max: Option<f64>,
    baseline_y: Option<f64>,
    baseline_label: Option<&str>,
    show_values: bool,
    divider_after: Option<usize>,
    series_list: &[BarSeries],
    delta_tags: &[BarDeltaTag],
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let pal = theme.series();
    let n_cat = categories.len();
    let n_ser = series_list.len();
    if n_cat == 0 || n_ser == 0 {
        return String::new();
    }
    let raw_max = series_list
        .iter()
        .flat_map(|s| {
            s.values
                .iter()
                .enumerate()
                .map(|(i, &v)| v + s.errors.get(i).and_then(|e| *e).unwrap_or(0.0))
        })
        .chain(baseline_y)
        .fold(0.0_f64, f64::max);
    let y0 = y_min.unwrap_or(0.0);
    // Calibrated rate ceiling: never overshoot [0, 1] metrics to 1.2!
    let y1 = y_max.unwrap_or(if raw_max <= 1.0 {
        if show_values || !delta_tags.is_empty() {
            1.08
        } else {
            1.0
        }
    } else {
        raw_max * 1.14
    });

    let pl = 32.0;
    let pr = 8.0;
    let pt = if show_values && !delta_tags.is_empty() {
        26.0
    } else {
        18.0
    };
    let pb = 22.0;
    let pw = (vb_w - pl - pr).max(50.0);
    let ph = (vb_h - pt - pb).max(40.0);
    let ty = |y: f64| pt + ph - ((y - y0) / (y1 - y0).max(1e-9)).clamp(0.0, 1.0) * ph;

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );

    // Compact horizontal borderless legend
    let leg_w = (pw / (n_ser as f64)).max(36.0);
    for (i, s) in series_list.iter().enumerate() {
        let col = pal[s.color_idx.unwrap_or(i) % pal.len()];
        let lx = pl + (i as f64) * leg_w;
        let _ = write!(
            svg,
            r#"<rect x="{lx:.1}" y="4.0" width="7.5" height="5.2" rx="1.0" fill="{col}"/><text x="{:.1}" y="8.8" font-size="8.5" fill="{}">{}</text>"#,
            lx + 10.0,
            theme.ink(),
            esc_svg(&s.name)
        );
    }

    // Gridlines & ticks (skip tick > 1.0 if raw_max <= 1.0 so rate axes show clean 0.0..1.0)
    for yv in nice_linear_ticks(y0, y1, 5) {
        if raw_max <= 1.0 && yv > 1.001 {
            continue;
        }
        let yy = ty(yv);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.55" stroke-dasharray="2.5 2"/>"#,
            pl + pw,
            theme.grid()
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="end">{}</text>"#,
            pl - 4.0,
            yy + 2.3,
            theme.muted(),
            fmt_tick(yv)
        );
    }

    let group_w = pw / (n_cat as f64);
    let inner_w = group_w * 0.74;
    let bar_w = (inner_w / (n_ser as f64)).max(4.0);

    for (ci, cat) in categories.iter().enumerate() {
        let gx = pl + (ci as f64) * group_w + (group_w - inner_w) / 2.0;
        for (si, s) in series_list.iter().enumerate() {
            let val = s.values.get(ci).copied().unwrap_or(0.0);
            let err = s.errors.get(ci).and_then(|e| *e).unwrap_or(0.0);
            let col = pal[s.color_idx.unwrap_or(si) % pal.len()];
            let bx = gx + (si as f64) * bar_w;
            let by = ty(val);
            let bh = (pt + ph - by).max(0.5);
            let opacity = if s.is_ours { "1.0" } else { "0.86" };
            let _ = write!(
                svg,
                r#"<rect x="{:.2}" y="{by:.2}" width="{:.2}" height="{bh:.2}" rx="0.9" fill="{col}" fill-opacity="{opacity}"/>"#,
                bx + 0.5,
                (bar_w - 1.0).max(2.0)
            );
            if err > 0.0 {
                let cx = bx + bar_w / 2.0;
                let ey0 = ty(val + err);
                let ey1 = ty((val - err).max(y0));
                let _ = write!(
                    svg,
                    r#"<line x1="{cx:.2}" y1="{ey0:.2}" x2="{cx:.2}" y2="{ey1:.2}" stroke="{}" stroke-width="0.75"/><line x1="{:.2}" y1="{ey0:.2}" x2="{:.2}" y2="{ey0:.2}" stroke="{}" stroke-width="0.75"/><line x1="{:.2}" y1="{ey1:.2}" x2="{:.2}" y2="{ey1:.2}" stroke="{}" stroke-width="0.75"/>"#,
                    theme.ink(),
                    cx - 2.0,
                    cx + 2.0,
                    theme.ink(),
                    cx - 2.0,
                    cx + 2.0,
                    theme.ink()
                );
            }
            if show_values {
                let cx = bx + bar_w / 2.0;
                let _ = write!(
                    svg,
                    r#"<text x="{cx:.1}" y="{:.1}" font-size="8.0" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
                    (ty(val + err) - 2.2).max(pt + 6.0),
                    theme.ink(),
                    fmt_tick(val)
                );
            }
        }
        // Category label
        let cx = pl + ((ci as f64) + 0.5) * group_w;
        let _ = write!(
            svg,
            r#"<text x="{cx:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="middle">{}</text>"#,
            pt + ph + 11.0,
            theme.ink(),
            esc_svg(cat)
        );
        if divider_after == Some(ci) && ci + 1 < n_cat {
            let dx = pl + ((ci + 1) as f64) * group_w;
            let _ = write!(
                svg,
                r#"<line x1="{dx:.1}" y1="{pt:.1}" x2="{dx:.1}" y2="{:.1}" stroke="{}" stroke-width="0.75" stroke-dasharray="2.5 2"/>"#,
                pt + ph,
                theme.muted()
            );
        }
    }

    // Crisp direct delta tags stacked cleanly ABOVE bar value labels (ZERO value/delta collision!)
    for dt in delta_tags {
        if let Some(s) = series_list.get(dt.series_idx) {
            if let Some(&val) = s.values.get(dt.category_idx) {
                let err = s
                    .errors
                    .get(dt.category_idx)
                    .and_then(|e| *e)
                    .unwrap_or(0.0);
                let col = pal[s.color_idx.unwrap_or(dt.series_idx) % pal.len()];
                let gx = pl + (dt.category_idx as f64) * group_w + (group_w - inner_w) / 2.0;
                let cx = gx + ((dt.series_idx as f64) + 0.5) * bar_w;
                let value_offset = if show_values { 11.8 } else { 3.0 };
                let cy = (ty(val + err) - value_offset).max(16.5);
                let _ = write!(
                    svg,
                    r#"<text x="{cx:.1}" y="{cy:.1}" font-size="8.2" font-weight="700" fill="{col}" text-anchor="middle">{}</text>"#,
                    esc_svg(&dt.text)
                );
            }
        }
    }

    if let Some(by) = baseline_y {
        let yy = ty(by);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.9" stroke-dasharray="3.5 2"/>"#,
            pl + pw,
            theme.muted()
        );
        if let Some(bl) = baseline_label {
            let _ = write!(
                svg,
                r#"<text x="{:.1}" y="{:.1}" font-size="8.1" fill="{}" text-anchor="end">{}</text>"#,
                pl + pw - 2.0,
                yy - 2.2,
                theme.muted(),
                esc_svg(bl)
            );
        }
    }

    let _ = write!(
        svg,
        r#"<path d="M{pl:.1},{pt:.1} V{:.1} H{:.1}" fill="none" stroke="{}" stroke-width="0.85"/>"#,
        pt + ph,
        pl + pw,
        theme.ink()
    );
    let _ = write!(
        svg,
        r#"<text x="9.5" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle" transform="rotate(-90 9.5 {:.1})">{}</text>"#,
        pt + ph / 2.0,
        theme.ink(),
        pt + ph / 2.0,
        esc_svg(ylabel)
    );
    svg.push_str("</svg>");
    svg
}

#[allow(clippy::too_many_arguments)]
fn render_pareto_chart(
    xlabel: &str,
    ylabel: &str,
    log_x: bool,
    x_min: Option<f64>,
    x_max: Option<f64>,
    y_min: Option<f64>,
    y_max: Option<f64>,
    better_corner: Option<&str>,
    curves: &[ParetoCurve],
    points: &[ParetoPoint],
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let pal = theme.series();
    let mut xs: Vec<f64> = points.iter().map(|p| p.x).collect();
    let mut ys: Vec<f64> = points.iter().map(|p| p.y).collect();
    for c in curves {
        for &(x, y, _) in &c.points {
            xs.push(x);
            ys.push(y);
        }
    }
    if xs.is_empty() || ys.is_empty() {
        return String::new();
    }
    let raw_x0 = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let raw_x1 = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let raw_y0 = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let raw_y1 = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let (x0, x1) = if log_x {
        (
            x_min.unwrap_or_else(|| raw_x0.max(1e-6) * 0.65),
            x_max.unwrap_or(raw_x1 * 1.5),
        )
    } else {
        let sp = (raw_x1 - raw_x0).max(1e-6);
        (
            x_min.unwrap_or(raw_x0 - sp * 0.1),
            x_max.unwrap_or(raw_x1 + sp * 0.12),
        )
    };
    let yspan = (raw_y1 - raw_y0).max(1e-6);
    let y0 = y_min.unwrap_or(raw_y0 - yspan * 0.12);
    let y1 = y_max.unwrap_or(raw_y1 + yspan * 0.14);

    let pl = 34.0;
    let pr = 10.0;
    let pt = if curves.is_empty() { 10.0 } else { 18.0 };
    let pb = 25.0;
    let pw = (vb_w - pl - pr).max(50.0);
    let ph = (vb_h - pt - pb).max(40.0);

    let tx = |x: f64| -> f64 {
        let u = if log_x {
            (x.max(1e-9).log10() - x0.max(1e-9).log10())
                / (x1.max(x0 * 1.01).log10() - x0.max(1e-9).log10()).max(1e-9)
        } else {
            (x - x0) / (x1 - x0).max(1e-9)
        };
        pl + u.clamp(0.0, 1.0) * pw
    };
    let ty = |y: f64| pt + ph - ((y - y0) / (y1 - y0).max(1e-9)).clamp(0.0, 1.0) * ph;

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );

    // Compact legend for curves
    if !curves.is_empty() {
        let lw = (pw / (curves.len() as f64)).max(50.0);
        for (i, c) in curves.iter().enumerate() {
            let col = pal[c.color_idx.unwrap_or(i) % pal.len()];
            let lx = pl + (i as f64) * lw;
            let dash = if c.dashed {
                r#" stroke-dasharray="3.5 2""#
            } else {
                ""
            };
            let _ = write!(
                svg,
                r##"<line x1="{lx:.1}" y1="7.0" x2="{:.1}" y2="7.0" stroke="{col}" stroke-width="1.6"{dash}/><circle cx="{:.1}" cy="7.0" r="2.3" fill="{col}" stroke="#FFFFFF" stroke-width="0.6"/><text x="{:.1}" y="9.2" font-size="8.5" fill="{}">{}</text>"##,
                lx + 11.0,
                lx + 5.5,
                lx + 14.0,
                theme.ink(),
                esc_svg(&c.name)
            );
        }
    }

    // Gridlines & ticks
    for yv in nice_linear_ticks(y0, y1, 5) {
        let yy = ty(yv);
        let _ = write!(
            svg,
            r#"<line x1="{pl:.1}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}" stroke="{}" stroke-width="0.55" stroke-dasharray="2.5 2"/>"#,
            pl + pw,
            theme.grid()
        );
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="end">{}</text>"#,
            pl - 4.0,
            yy + 2.3,
            theme.muted(),
            fmt_tick(yv)
        );
    }
    let x_ticks = if log_x {
        log_ticks(x0, x1)
    } else {
        nice_linear_ticks(x0, x1, 5)
    };
    for xv in x_ticks {
        let xx = tx(xv);
        let _ = write!(
            svg,
            r#"<line x1="{xx:.1}" y1="{pt:.1}" x2="{xx:.1}" y2="{:.1}" stroke="{}" stroke-width="0.45" stroke-dasharray="2.5 2"/>"#,
            pt + ph,
            theme.grid()
        );
        let _ = write!(
            svg,
            r#"<text x="{xx:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="middle">{}</text>"#,
            pt + ph + 10.5,
            theme.muted(),
            fmt_tick(xv)
        );
    }

    // Optional Better corner indicator
    if let Some(corner) = better_corner {
        let (bx, anchor) = if corner.contains("left") {
            (pl + 4.0, "start")
        } else {
            (pl + pw - 4.0, "end")
        };
        let _ = write!(
            svg,
            r#"<text x="{bx:.1}" y="{:.1}" font-size="8.2" font-style="italic" font-weight="600" fill="{}" text-anchor="{anchor}">Better ↖</text>"#,
            pt + 9.5,
            pal[1]
        );
    }

    // Connected frontier curves
    let mut occupied: Vec<(f64, f64, f64, f64)> = Vec::new();
    for (i, c) in curves.iter().enumerate() {
        let col = pal[c.color_idx.unwrap_or(i) % pal.len()];
        let dash = if c.dashed {
            r#" stroke-dasharray="4 2.2""#
        } else {
            ""
        };
        let sw = if c.is_ours { 1.85 } else { 1.3 };
        let d: String = c
            .points
            .iter()
            .enumerate()
            .map(|(k, &(x, y, _))| {
                let cmd = if k == 0 { "M" } else { "L" };
                format!("{cmd}{:.1},{:.1}", tx(x), ty(y))
            })
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(
            svg,
            r#"<path d="{d}" fill="none" stroke="{col}" stroke-width="{sw:.2}" stroke-linejoin="round"{dash}/>"#
        );
        for &(x, y, ref tag) in &c.points {
            let (px, py) = (tx(x), ty(y));
            let r = if c.is_ours { 3.3 } else { 2.7 };
            svg.push_str(&render_marker(
                if i == 0 { "circle" } else { "square" },
                px,
                py,
                r,
                col,
            ));
            occupied.push((px - 4.0, py - 4.0, px + 4.0, py + 4.0));
            if let Some(t) = tag.as_deref() {
                let (lx, ly, anchor) = place_label_no_overlap(
                    px,
                    py,
                    t,
                    &occupied,
                    pl + 2.0,
                    pl + pw - 2.0,
                    pt + 8.0,
                    pt + ph - 3.0,
                );
                let lw = (t.chars().count() as f64) * 3.7;
                let bx0 = match anchor {
                    "end" => lx - lw,
                    "middle" => lx - lw / 2.0,
                    _ => lx,
                };
                occupied.push((bx0, ly - 7.5, bx0 + lw, ly + 1.5));
                let _ = write!(
                    svg,
                    r#"<text x="{lx:.1}" y="{ly:.1}" font-size="8.3" font-weight="700" fill="{col}" text-anchor="{anchor}">{}</text>"#,
                    esc_svg(t)
                );
            }
        }
    }

    // Discrete baseline / target points with 2D greedy collision-free label placement
    let markers = ["diamond", "triangle", "square", "circle"];
    for (i, p) in points.iter().enumerate() {
        let col = pal[p
            .color_idx
            .unwrap_or(if p.is_ours { 0 } else { (i + 2) % pal.len() })
            % pal.len()];
        let mk = p.marker.as_deref().unwrap_or(if p.is_ours {
            "circle"
        } else {
            markers[i % markers.len()]
        });
        let (px, py) = (tx(p.x), ty(p.y));
        let r = if p.is_ours { 3.8 } else { 3.0 };
        svg.push_str(&render_marker(mk, px, py, r, col));
        occupied.push((px - 4.5, py - 4.5, px + 4.5, py + 4.5));
    }
    for (i, p) in points.iter().enumerate() {
        let col = pal[p
            .color_idx
            .unwrap_or(if p.is_ours { 0 } else { (i + 2) % pal.len() })
            % pal.len()];
        let (px, py) = (tx(p.x), ty(p.y));
        let (lx, ly, anchor) = place_label_no_overlap(
            px,
            py,
            &p.label,
            &occupied,
            pl + 2.0,
            pl + pw - 2.0,
            pt + 8.0,
            pt + ph - 3.0,
        );
        let lw = (p.label.chars().count() as f64) * 3.7;
        let bx0 = match anchor {
            "end" => lx - lw,
            "middle" => lx - lw / 2.0,
            _ => lx,
        };
        occupied.push((bx0, ly - 7.5, bx0 + lw, ly + 1.5));
        // Short clean hairline leader ONLY if displaced > 12pt from point center
        let dist = ((lx - px).powi(2) + (ly - py).powi(2)).sqrt();
        if dist > 13.0 {
            let _ = write!(
                svg,
                r#"<line x1="{px:.1}" y1="{py:.1}" x2="{lx:.1}" y2="{:.1}" stroke="{col}" stroke-width="0.6" stroke-opacity="0.7"/>"#,
                ly - 2.5
            );
        }
        let fw = if p.is_ours { "700" } else { "600" };
        let _ = write!(
            svg,
            r#"<text x="{lx:.1}" y="{ly:.1}" font-size="8.4" font-weight="{fw}" fill="{col}" text-anchor="{anchor}">{}</text>"#,
            esc_svg(&p.label)
        );
    }

    let _ = write!(
        svg,
        r#"<path d="M{pl:.1},{pt:.1} V{:.1} H{:.1}" fill="none" stroke="{}" stroke-width="0.85"/>"#,
        pt + ph,
        pl + pw,
        theme.ink()
    );
    let _ = write!(
        svg,
        r#"<text x="{:.1}" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle">{}</text>"#,
        pl + pw / 2.0,
        vb_h - 3.0,
        theme.ink(),
        esc_svg(xlabel)
    );
    let _ = write!(
        svg,
        r#"<text x="9.5" y="{:.1}" font-size="9.2" font-weight="600" fill="{}" text-anchor="middle" transform="rotate(-90 9.5 {:.1})">{}</text>"#,
        pt + ph / 2.0,
        theme.ink(),
        pt + ph / 2.0,
        esc_svg(ylabel)
    );
    svg.push_str("</svg>");
    svg
}

#[allow(clippy::too_many_arguments)]
fn place_label_no_overlap(
    px: f64,
    py: f64,
    label: &str,
    occupied: &[(f64, f64, f64, f64)],
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
) -> (f64, f64, &'static str) {
    let lw = (label.chars().count() as f64) * 3.7;
    let lh = 8.5;
    // Candidate offsets `(dx, dy, anchor)` prioritizing crisp close placements, then stepped offsets.
    let candidates: [(f64, f64, &str); 12] = [
        (7.0, -5.0, "start"),
        (-7.0, -5.0, "end"),
        (7.5, 9.5, "start"),
        (-7.5, 9.5, "end"),
        (0.0, -8.5, "middle"),
        (0.0, 12.5, "middle"),
        (9.0, -14.5, "start"),
        (-9.0, -14.5, "end"),
        (9.0, 16.5, "start"),
        (-9.0, 16.5, "end"),
        (-7.5, -21.0, "end"),
        (7.5, 22.0, "start"),
    ];
    let mut best = (px + 5.5, (py - 4.5).clamp(min_y, max_y), "start");
    let mut best_cost = f64::INFINITY;
    for (idx, &(dx, dy, anchor)) in candidates.iter().enumerate() {
        let lx = px + dx;
        let ly = py + dy;
        let x0 = match anchor {
            "end" => lx - lw,
            "middle" => lx - lw / 2.0,
            _ => lx,
        };
        let x1 = x0 + lw;
        let y0 = ly - lh;
        let y1 = ly + 1.5;
        let mut cost = (idx as f64) * 1.5;
        if x0 < min_x {
            cost += (min_x - x0) * 8.0 + 40.0;
        }
        if x1 > max_x {
            cost += (x1 - max_x) * 8.0 + 40.0;
        }
        if y0 < min_y {
            cost += (min_y - y0) * 8.0 + 40.0;
        }
        if y1 > max_y {
            cost += (y1 - max_y) * 8.0 + 40.0;
        }
        for &(ox0, oy0, ox1, oy1) in occupied {
            let iw = (x1.min(ox1) - x0.max(ox0)).max(0.0);
            let ih = (y1.min(oy1) - y0.max(oy0)).max(0.0);
            if iw > 0.0 && ih > 0.0 {
                cost += 200.0 + iw * ih * 4.0;
            }
        }
        if cost < best_cost {
            best_cost = cost;
            best = (lx, ly, anchor);
        }
    }
    best
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f64 + (b.0 as f64 - a.0 as f64) * t).round() as u8,
        (a.1 as f64 + (b.1 as f64 - a.1 as f64) * t).round() as u8,
        (a.2 as f64 + (b.2 as f64 - a.2 as f64) * t).round() as u8,
    )
}

fn render_heatmap_chart(
    row_labels: &[String],
    col_labels: &[String],
    values: &[Vec<f64>],
    value_format: Option<&str>,
    color_scale: Option<&str>,
    colorbar_label: Option<&str>,
    theme: AcademicTheme,
    vb_w: f64,
    vb_h: f64,
) -> String {
    let nrows = row_labels.len().min(values.len());
    let ncols = col_labels.len();
    if nrows == 0 || ncols == 0 {
        return String::new();
    }
    let flat: Vec<f64> = values
        .iter()
        .take(nrows)
        .flat_map(|r| r.iter().take(ncols).copied())
        .filter(|v| v.is_finite())
        .collect();
    let vmin = flat.iter().copied().fold(f64::INFINITY, f64::min);
    let vmax = flat.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let span = (vmax - vmin).max(1e-9);

    let pl = 44.0;
    let pr = 36.0;
    let pt = 10.0;
    let pb = 22.0;
    let pw = (vb_w - pl - pr).max(40.0);
    let ph = (vb_h - pt - pb).max(40.0);
    let cw = pw / (ncols as f64);
    let ch = ph / (nrows as f64);

    let (c_lo, c_mid, c_hi) = match color_scale.unwrap_or("slate_blue") {
        "diverging" => ((196, 90, 50), (248, 249, 251), (43, 91, 132)),
        "teal" => ((242, 249, 247), (120, 188, 173), (23, 98, 84)),
        _ => ((243, 246, 250), (125, 165, 204), (31, 69, 108)),
    };

    let mut svg = format!(
        r#"<svg viewBox="0 0 {vb_w:.1} {vb_h:.1}" width="100%" height="100%" style="display:block;" xmlns="http://www.w3.org/2000/svg">"#
    );
    for r in 0..nrows {
        let y = pt + (r as f64) * ch;
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="end">{}</text>"#,
            pl - 4.0,
            y + ch / 2.0 + 2.3,
            theme.ink(),
            esc_svg(&row_labels[r])
        );
        for c in 0..ncols {
            let x = pl + (c as f64) * cw;
            let v = values[r].get(c).copied().unwrap_or(vmin);
            let t = ((v - vmin) / span).clamp(0.0, 1.0);
            let rgb = if t < 0.5 {
                lerp_rgb(c_lo, c_mid, t * 2.0)
            } else {
                lerp_rgb(c_mid, c_hi, (t - 0.5) * 2.0)
            };
            let lum = 0.2126 * (rgb.0 as f64) + 0.7152 * (rgb.1 as f64) + 0.0722 * (rgb.2 as f64);
            let txt_c = if lum < 138.0 { "#FFFFFF" } else { theme.ink() };
            let txt = match value_format.unwrap_or("auto") {
                "pct" => format!("{:.1}%", v * 100.0),
                "int" => format!("{}", v.round() as i64),
                "decimal2" => format!("{v:.2}"),
                "decimal1" => format!("{v:.1}"),
                _ => fmt_tick(v),
            };
            let _ = write!(
                svg,
                r##"<rect x="{x:.1}" y="{y:.1}" width="{cw:.1}" height="{ch:.1}" fill="rgb({},{},{})" stroke="#FFFFFF" stroke-width="0.9"/>"##,
                rgb.0, rgb.1, rgb.2
            );
            let _ = write!(
                svg,
                r#"<text x="{:.1}" y="{:.1}" font-size="8.4" font-weight="600" fill="{txt_c}" text-anchor="middle">{txt}</text>"#,
                x + cw / 2.0,
                y + ch / 2.0 + 2.3
            );
        }
    }
    for (c, cl) in col_labels.iter().enumerate() {
        let x = pl + ((c as f64) + 0.5) * cw;
        let _ = write!(
            svg,
            r#"<text x="{x:.1}" y="{:.1}" font-size="8.6" fill="{}" text-anchor="middle">{}</text>"#,
            pt + ph + 11.0,
            theme.ink(),
            esc_svg(cl)
        );
    }
    // Compact vertical colorbar
    let cb_x = pl + pw + 6.0;
    let cb_w = 6.5;
    let steps = 16usize;
    for s in 0..steps {
        let t = 1.0 - (s as f64) / ((steps - 1) as f64);
        let rgb = if t < 0.5 {
            lerp_rgb(c_lo, c_mid, t * 2.0)
        } else {
            lerp_rgb(c_mid, c_hi, (t - 0.5) * 2.0)
        };
        let sy = pt + (s as f64) * (ph / (steps as f64));
        let _ = write!(
            svg,
            r#"<rect x="{cb_x:.1}" y="{sy:.1}" width="{cb_w:.1}" height="{:.2}" fill="rgb({},{},{})"/>"#,
            ph / (steps as f64) + 0.3,
            rgb.0,
            rgb.1,
            rgb.2
        );
    }
    let _ = write!(
        svg,
        r#"<rect x="{cb_x:.1}" y="{pt:.1}" width="{cb_w:.1}" height="{ph:.1}" fill="none" stroke="{}" stroke-width="0.5"/><text x="{:.1}" y="{:.1}" font-size="8.0" fill="{}">{}</text><text x="{:.1}" y="{:.1}" font-size="8.0" fill="{}">{}</text>"#,
        theme.hairline(),
        cb_x + cb_w + 2.5,
        pt + 5.0,
        theme.muted(),
        fmt_tick(vmax),
        cb_x + cb_w + 2.5,
        pt + ph,
        theme.muted(),
        fmt_tick(vmin)
    );
    if let Some(cbl) = colorbar_label {
        let _ = write!(
            svg,
            r#"<text x="{:.1}" y="{:.1}" font-size="8.1" fill="{}" text-anchor="middle">{}</text>"#,
            cb_x + cb_w / 2.0,
            pt + ph + 11.0,
            theme.muted(),
            esc_svg(cbl)
        );
    }
    svg.push_str("</svg>");
    svg
}

/// Compile a `FigureBlueprintSpec` into self-contained HTML+CSS+SVG ready for
/// `figure_math::expand_math_macros` + `figure_studio::expand_icon_macros` +
/// deterministic Headless Chromium -> vector PDF rendering.
pub fn compile_figure_blueprint_html(spec: &FigureBlueprintSpec) -> Result<String, String> {
    if spec.panels.is_empty() || spec.panels.len() > 4 {
        return Err(format!(
            "FigureBlueprintSpec requires 1..=4 panels, got {}",
            spec.panels.len()
        ));
    }
    let w = spec.width_mm.clamp(68.0, 260.0);
    let h = spec.height_mm.clamp(34.0, 185.0);
    let is_grid = spec.layout.eq_ignore_ascii_case("grid") && spec.panels.len() >= 3;
    let total_weight: f64 = spec.panels.iter().map(|p| p.width_weight.max(0.25)).sum();
    let cols_css = if is_grid {
        "1fr 1fr".to_string()
    } else {
        spec.panels
            .iter()
            .map(|p| format!("{:.3}fr", p.width_weight.max(0.25) / total_weight))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let mut panels_html = String::new();
    for panel in &spec.panels {
        let panel_w_mm = if is_grid {
            w / 2.0 - 4.0
        } else {
            w * (panel.width_weight.max(0.25) / total_weight) - 3.0
        };
        let panel_h_mm = if is_grid { h / 2.0 - 8.0 } else { h - 10.0 };
        // Convert mm -> logical SVG viewBox pt (1 mm = 2.83465 pt) for crisp 1:1 typography!
        let vb_w = (panel_w_mm * 2.83465).max(110.0);
        let vb_h = (panel_h_mm * 2.83465).max(85.0);

        let body_html = match &panel.content {
            PanelContent::WorkedContrast {
                shared_input_label,
                shared_input_text,
                branches,
            } => render_worked_contrast(
                shared_input_label.as_deref(),
                shared_input_text.as_deref(),
                branches,
                spec.theme,
            ),
            PanelContent::ShiftScatter {
                xlabel,
                ylabel,
                x_min,
                x_max,
                y_min,
                y_max,
                before_label,
                after_label,
                points,
            } => render_shift_scatter(
                xlabel,
                ylabel,
                *x_min,
                *x_max,
                *y_min,
                *y_max,
                before_label.as_deref(),
                after_label.as_deref(),
                points,
                spec.theme,
                vb_w,
                vb_h,
            ),
            PanelContent::TokenMaskGrid {
                query_label,
                tokens,
                threshold_label,
                threshold_fraction,
                mask_title,
                mask_rows,
                mask_legend,
                memory_title,
                memory_segments,
                equation_latex,
            } => render_token_mask_grid(
                query_label.as_deref(),
                tokens,
                threshold_label.as_deref(),
                *threshold_fraction,
                mask_title.as_deref(),
                mask_rows,
                mask_legend,
                memory_title.as_deref(),
                memory_segments,
                equation_latex.as_deref(),
                spec.theme,
            ),
            PanelContent::EquationContrast { items, takeaway } => {
                render_equation_contrast(items, takeaway.as_deref(), spec.theme)
            }
            PanelContent::PhaseCurve {
                xlabel,
                ylabel,
                x_ticks,
                regimes,
                curves,
                vlines,
            } => render_phase_curve(
                xlabel, ylabel, x_ticks, regimes, curves, vlines, spec.theme, vb_w, vb_h,
            ),
            PanelContent::ArchitectureSchematic {
                horizontal,
                stages,
                legend,
            } => render_architecture_schematic(*horizontal, stages, legend, spec.theme),
            PanelContent::LineChart {
                xlabel,
                ylabel,
                log_x,
                log_y,
                x_tick_labels,
                y_min,
                y_max,
                baseline_y,
                baseline_label,
                shade_between,
                series,
                secondary_ylabel,
                secondary_log_y,
                secondary_series,
                callouts,
            } => render_line_chart(
                xlabel,
                ylabel,
                *log_x,
                *log_y,
                x_tick_labels,
                *y_min,
                *y_max,
                *baseline_y,
                baseline_label.as_deref(),
                *shade_between,
                series,
                secondary_ylabel.as_deref(),
                *secondary_log_y,
                secondary_series.as_ref(),
                callouts,
                spec.theme,
                vb_w,
                vb_h,
            ),
            PanelContent::BarChart {
                ylabel,
                categories,
                y_min,
                y_max,
                baseline_y,
                baseline_label,
                show_values,
                divider_after,
                series,
                delta_tags,
            } => render_bar_chart(
                ylabel,
                categories,
                *y_min,
                *y_max,
                *baseline_y,
                baseline_label.as_deref(),
                *show_values,
                *divider_after,
                series,
                delta_tags,
                spec.theme,
                vb_w,
                vb_h,
            ),
            PanelContent::ParetoChart {
                xlabel,
                ylabel,
                log_x,
                x_min,
                x_max,
                y_min,
                y_max,
                better_corner,
                curves,
                points,
            } => render_pareto_chart(
                xlabel,
                ylabel,
                *log_x,
                *x_min,
                *x_max,
                *y_min,
                *y_max,
                better_corner.as_deref(),
                curves,
                points,
                spec.theme,
                vb_w,
                vb_h,
            ),
            PanelContent::HeatmapChart {
                row_labels,
                col_labels,
                values,
                value_format,
                color_scale,
                colorbar_label,
            } => render_heatmap_chart(
                row_labels,
                col_labels,
                values,
                value_format.as_deref(),
                color_scale.as_deref(),
                colorbar_label.as_deref(),
                spec.theme,
                vb_w,
                vb_h,
            ),
        };

        let tag_html = if panel.tag.trim().is_empty() {
            String::new()
        } else {
            format!(
                r#"<span class="ab-ptag">{}</span>"#,
                esc_preserve_macros(&panel.tag)
            )
        };
        let _ = write!(
            panels_html,
            r#"<div class="ab-panel"><div class="ab-phead">{tag_html}<span class="ab-ptitle">{}</span></div><div class="ab-pbody">{body_html}</div></div>"#,
            esc_preserve_macros(&panel.title)
        );
    }

    let divider_css = if spec.panel_dividers && !is_grid {
        ".ab-panel + .ab-panel { border-left: 0.5pt solid #E2E8F0; padding-left: 2.6mm; }"
    } else {
        ""
    };
    let ink = spec.theme.ink();
    let muted = spec.theme.muted();
    let hairline = spec.theme.hairline();
    let zone = spec.theme.zone_bg();

    Ok(format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  @page {{ size: {w:.1}mm {h:.1}mm; margin: 0; }}
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{
    width: {w:.1}mm; height: {h:.1}mm; background: #FFFFFF;
    font-family: "Liberation Sans", "Helvetica Neue", "Inter", "DejaVu Sans", sans-serif;
    color: {ink}; overflow: hidden;
    -webkit-print-color-adjust: exact; print-color-adjust: exact;
  }}
  .ab-canvas {{
    width: {w:.1}mm; height: {h:.1}mm; padding: 1.4mm 1.8mm;
    display: grid; grid-template-columns: {cols_css}; gap: 2.8mm;
  }}
  .ab-panel {{ display: flex; flex-direction: column; min-width: 0; min-height: 0; }}
  {divider_css}
  .ab-phead {{
    display: flex; align-items: baseline; justify-content: center; gap: 1.0mm;
    padding-bottom: 0.9mm; margin-bottom: 1.2mm; border-bottom: 0.5pt solid #E2E8F0;
    white-space: nowrap;
  }}
  .ab-ptag {{ font-size: 8.0pt; font-weight: 700; color: {ink}; }}
  .ab-ptitle {{ font-size: 7.8pt; font-weight: 600; color: {ink}; letter-spacing: -0.01em; }}
  .ab-pbody {{ flex: 1; display: flex; flex-direction: column; min-height: 0; justify-content: center; }}

  /* Problem Worked Contrast */
  .ab-input {{
    background: {zone}; border: 0.6pt solid {hairline}; border-radius: 1.0mm;
    padding: 1.1mm 1.6mm; margin-bottom: 1.4mm; font-size: 6.8pt; line-height: 1.3;
  }}
  .ab-input-lbl {{ font-weight: 700; color: {muted}; margin-right: 1.2mm; text-transform: uppercase; font-size: 6.1pt; }}
  .ab-branches {{ display: grid; grid-template-columns: 1fr 1fr; gap: 1.8mm; align-items: stretch; }}
  .ab-branch {{ border-radius: 0.8mm; padding: 1.6mm 1.8mm; display: flex; flex-direction: column; gap: 1.3mm; justify-content: space-between; }}
  .ab-br-title {{ font-size: 7.2pt; font-weight: 700; }}
  .ab-step {{ font-size: 6.7pt; line-height: 1.32; color: {ink}; }}
  .ab-step-tag {{ font-weight: 700; color: {muted}; margin-right: 0.9mm; }}
  .ab-step-hl {{ font-weight: 600; }}
  .ab-outcome {{ margin-top: 0.8mm; padding-top: 1.0mm; border-top: 0.5pt solid {hairline}; font-size: 6.7pt; font-weight: 700; }}
  .ab-eq-math svg, .ab-eq-strip svg, .ab-outcome svg, .ab-node svg {{ max-width: 100%; height: auto; vertical-align: middle; }}

  /* Mechanism Token/Mask/Memory */
  .ab-mech-col {{ display: flex; flex-direction: column; gap: 1.2mm; height: 100%; justify-content: space-between; }}
  .ab-qbar {{
    background: {zone}; border: 0.6pt solid {hairline}; border-radius: 0.9mm;
    padding: 0.9mm 1.4mm; font-size: 6.9pt; font-weight: 600; text-align: center; color: {ink};
  }}
  .ab-eq-strip {{
    background: #FFFFFF; border: 0.6pt solid {hairline}; border-radius: 0.9mm;
    padding: 1.0mm 1.2mm; text-align: center;
  }}
  .ab-subhdr {{ font-size: 6.5pt; font-weight: 600; color: {muted}; text-align: center; }}
  .ab-mem-strip {{ display: flex; gap: 0.7mm; }}
  .ab-mem-seg {{ border: 0.7pt solid {hairline}; border-radius: 0.8mm; padding: 0.8mm 0.6mm; text-align: center; min-width: 0; }}
  .ab-mem-l {{ font-size: 6.3pt; font-weight: 700; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .ab-mem-s {{ font-size: 6.0pt; opacity: 0.85; }}

  /* Equation Contrast */
  .ab-eq-contrast {{ display: flex; flex-direction: column; gap: 1.5mm; justify-content: center; height: 100%; }}
  .ab-eq-card {{ border: 0.75pt solid {hairline}; border-radius: 1.0mm; padding: 1.6mm 1.8mm; }}
  .ab-eq-name {{ font-size: 6.8pt; font-weight: 700; margin-bottom: 0.9mm; }}
  .ab-eq-math {{ text-align: center; padding: 0.6mm 0; }}
  .ab-eq-note {{ font-size: 6.3pt; color: {muted}; margin-top: 0.7mm; text-align: center; }}
  .ab-eq-takeaway {{ font-size: 6.5pt; color: {ink}; font-style: italic; text-align: center; }}

  /* Method Architecture Schematic */
  .ab-arch-wrap {{ display: flex; flex-direction: column; height: 100%; justify-content: space-between; gap: 1.0mm; }}
  .ab-arch-col {{ display: flex; flex-direction: column; align-items: stretch; justify-content: center; gap: 0.4mm; flex: 1; }}
  .ab-arch-row {{ display: flex; flex-direction: row; align-items: center; justify-content: space-between; gap: 0.6mm; flex: 1; }}
  .ab-stage-grp {{ border: 0.65pt dashed {hairline}; border-radius: 1.2mm; padding: 1.0mm 1.2mm; background: {zone}; }}
  .ab-stage-plain {{ display: flex; flex-direction: column; }}
  .ab-grp-lbl {{ font-size: 6.1pt; font-weight: 600; color: {muted}; margin-bottom: 0.7mm; text-align: center; }}
  .ab-stage-nodes {{ display: flex; gap: 1.4mm; justify-content: center; align-items: stretch; }}
  .ab-node {{
    flex: 1; border: 0.75pt solid {ink}; border-radius: 1.0mm;
    padding: 1.0mm 1.3mm; text-align: center; display: flex; flex-direction: column; justify-content: center; min-width: 0;
  }}
  .ab-node-trap {{ border-radius: 0.6mm 0.6mm 2.2mm 2.2mm; border-top-width: 1.4pt; padding: 1.1mm 1.8mm; }}
  .ab-node-op {{ flex: 0 0 auto; border-radius: 999px; min-width: 7.5mm; padding: 0.8mm 1.4mm; align-self: center; }}
  .ab-node-gate {{ border-radius: 3.5mm; }}
  .ab-node-store {{ border-radius: 1.0mm; border-top-width: 1.6pt; border-bottom-width: 1.6pt; }}
  .ab-node-t {{ font-size: 6.9pt; font-weight: 700; line-height: 1.2; }}
  .ab-node-sub {{ font-size: 6.2pt; color: {muted}; margin-top: 0.35mm; line-height: 1.2; }}
  .ab-conn-v {{ display: flex; justify-content: center; align-items: center; gap: 1.2mm; height: 3.2mm; }}
  .ab-conn-h {{ display: flex; flex-direction: column; justify-content: center; align-items: center; flex-shrink: 0; }}
  .ab-edge-txt {{ font-size: 6.0pt; color: {muted}; font-weight: 600; white-space: nowrap; }}

  .ab-mini-leg {{
    display: flex; flex-wrap: wrap; justify-content: center; gap: 2.2mm;
    font-size: 6.1pt; color: {muted}; margin-top: 0.6mm;
  }}
  .ab-sw {{ display: inline-block; width: 2.4mm; height: 2.0mm; border-radius: 0.4mm; vertical-align: middle; margin-right: 0.6mm; }}
</style>
</head>
<body>
<div class="ab-canvas">{panels_html}</div>
</body>
</html>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blueprint_compiles_all_four_categories_without_ai_slop() {
        let spec = FigureBlueprintSpec {
            width_mm: 165.0,
            height_mm: 68.0,
            theme: AcademicTheme::Editorial,
            layout: "row".into(),
            panel_dividers: true,
            panels: vec![
                BlueprintPanel {
                    tag: "(a)".into(),
                    title: "Zipf Posting-List Pruning".into(),
                    width_weight: 1.05,
                    content: PanelContent::TokenMaskGrid {
                        query_label: Some("Query: \"Which liner sank in 1912?\"".into()),
                        tokens: vec![
                            TokenScoreCell {
                                token: "which".into(),
                                metric_label: "df 318k".into(),
                                magnitude: 0.96,
                                state: "prune".into(),
                            },
                            TokenScoreCell {
                                token: "liner".into(),
                                metric_label: "df 14k".into(),
                                magnitude: 0.24,
                                state: "keep".into(),
                            },
                            TokenScoreCell {
                                token: "1912".into(),
                                metric_label: "df 18k".into(),
                                magnitude: 0.30,
                                state: "anchor".into(),
                            },
                        ],
                        threshold_label: Some("D_max(N)".into()),
                        threshold_fraction: Some(0.45),
                        mask_title: None,
                        mask_rows: Vec::new(),
                        mask_legend: Vec::new(),
                        memory_title: Some("96.4 B/doc RAM Record".into()),
                        memory_segments: vec![
                            MemoryStripSegment {
                                label: "ID".into(),
                                size_label: "8B".into(),
                                bytes: 8.0,
                                tone: "muted".into(),
                            },
                            MemoryStripSegment {
                                label: "Pruned Keys".into(),
                                size_label: "56B".into(),
                                bytes: 56.0,
                                tone: "primary".into(),
                            },
                            MemoryStripSegment {
                                label: "Dict".into(),
                                size_label: "24B".into(),
                                bytes: 24.0,
                                tone: "secondary".into(),
                            },
                            MemoryStripSegment {
                                label: "CRC".into(),
                                size_label: "8B".into(),
                                bytes: 8.0,
                                tone: "muted".into(),
                            },
                        ],
                        equation_latex: Some(
                            r"D_{\max}(N)=\min(\alpha_0 N,\,C_0 N^{\gamma})".into(),
                        ),
                    },
                },
                BlueprintPanel {
                    tag: "(b)".into(),
                    title: "Dual-Track Routing and Claim Gate".into(),
                    width_weight: 1.15,
                    content: PanelContent::ArchitectureSchematic {
                        horizontal: false,
                        stages: vec![
                            ArchStage {
                                group_label: Some("Sub-Kilobyte RAM Index".into()),
                                edge_from_prev: None,
                                nodes: vec![
                                    ArchNode {
                                        title: "Lexical CCK-Scale".into(),
                                        subtitle: Some("Zipf-bounded keys".into()),
                                        shape: "block".into(),
                                        role: "novel".into(),
                                    },
                                    ArchNode {
                                        title: "Neural mGTE-Cal".into(),
                                        subtitle: Some("Zero-retrain transfer".into()),
                                        shape: "block".into(),
                                        role: "secondary".into(),
                                    },
                                ],
                            },
                            ArchStage {
                                group_label: None,
                                edge_from_prev: Some("top-1 doc id".into()),
                                nodes: vec![ArchNode {
                                    title: "Cold-Store Fetch + Reader".into(),
                                    subtitle: Some("Full text loaded on demand".into()),
                                    shape: "storage".into(),
                                    role: "neutral".into(),
                                }],
                            },
                            ArchStage {
                                group_label: None,
                                edge_from_prev: Some("claim check".into()),
                                nodes: vec![ArchNode {
                                    title: "Log-Odds Gate".into(),
                                    subtitle: Some(
                                        "{{MATH:\\log(P_{\\mathrm{ent}}/P_{\\mathrm{con}}) \\ge \\tau^*|7.0|#1E293B}}"
                                            .into(),
                                    ),
                                    shape: "gate".into(),
                                    role: "accent".into(),
                                }],
                            },
                        ],
                        legend: vec![],
                    },
                },
                BlueprintPanel {
                    tag: "(c)".into(),
                    title: "956k-Doc Recall vs. Latency".into(),
                    width_weight: 1.1,
                    content: PanelContent::ParetoChart {
                        xlabel: "Median Query Latency (ms, log)".into(),
                        ylabel: "Pooled R@1".into(),
                        log_x: true,
                        x_min: Some(0.25),
                        x_max: Some(35.0),
                        y_min: Some(0.15),
                        y_max: Some(0.50),
                        better_corner: Some("top_left".into()),
                        curves: vec![ParetoCurve {
                            name: "CCK-Scale (256B)".into(),
                            points: vec![
                                (0.68, 0.308, None),
                                (2.74, 0.417, Some("gamma=0.60".into())),
                                (20.18, 0.457, None),
                            ],
                            is_ours: true,
                            dashed: false,
                            color_idx: Some(0),
                        }],
                        points: vec![
                            ParetoPoint {
                                label: "Carmel-01".into(),
                                x: 0.52,
                                y: 0.222,
                                is_ours: false,
                                color_idx: Some(2),
                                marker: Some("triangle".into()),
                            },
                            ParetoPoint {
                                label: "DeMoura-05".into(),
                                x: 1.95,
                                y: 0.307,
                                is_ours: false,
                                color_idx: Some(3),
                                marker: Some("diamond".into()),
                            },
                            ParetoPoint {
                                label: "Blanco-10".into(),
                                x: 21.4,
                                y: 0.462,
                                is_ours: false,
                                color_idx: Some(4),
                                marker: Some("square".into()),
                            },
                            ParetoPoint {
                                label: "BM25-trunc".into(),
                                x: 19.76,
                                y: 0.458,
                                is_ours: false,
                                color_idx: Some(5),
                                marker: Some("circle".into()),
                            },
                        ],
                    },
                },
            ],
        };

        let html = compile_figure_blueprint_html(&spec).expect("compile blueprint");
        assert!(html.contains("@page { size: 165.0mm 68.0mm; margin: 0; }"));
        assert!(html.contains("{{MATH:D_{\\max}(N)"));
        assert!(!html.contains("✓") && !html.contains("✗"));
        // Expand macros and confirm zero unresolved macros remain
        let expanded = crate::research::figure_math::expand_math_macros(&html);
        assert!(!expanded.contains("{{MATH:"));
    }
}
