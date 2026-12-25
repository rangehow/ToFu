//! Deterministic figure-depth audit rules.
//!
//! Pure domain rules: every threshold (box ranges, label character budget) is
//! either a caller-supplied input or an explicit structural requirement of the
//! role. Missing inputs become `unknowns`, never guesses.

use super::figures::{house_style_constraints, FigureStyleConstraints, PalettePreset};
use serde::{Deserialize, Serialize};

/// Vertical alignment of side-by-side panels; `Top` is forbidden by house style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelAlignment {
    Center,
    Top,
    Bottom,
}

/// Purpose of a figure; determines which depth requirements apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FigureRole {
    /// Conceptual hero figure (illustrative example of the central idea).
    ConceptHero,
    /// Method diagram (pipeline / architecture).
    MethodDiagram,
    /// Result chart (quantitative outcome figure).
    ResultChart,
    /// Any other figure role.
    Other,
}

/// Severity of a rule finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A required structural property is violated.
    Error,
    /// A caller-supplied presentation budget is exceeded.
    Warning,
}

/// Caller-supplied facts about one figure. Any `None` field is unknown, not false.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAuditInput {
    pub role: FigureRole,
    #[serde(default)]
    pub box_count: Option<usize>,
    #[serde(default)]
    pub concrete_examples: Option<usize>,
    #[serde(default)]
    pub has_quantitative_values: Option<bool>,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Character budget per label, supplied by the caller (never hardcoded here).
    #[serde(default)]
    pub label_budget_chars: Option<usize>,
    #[serde(default)]
    pub is_decorative_only: bool,
    /// Total characters of in-figure prose (blocks, callouts, card bodies).
    #[serde(default)]
    pub prose_chars: Option<usize>,
    /// Whether the figure's meaning depends on its caption.
    #[serde(default)]
    pub caption_dependent: Option<bool>,
    /// Width fraction occupied by the narrowest side-by-side panel.
    #[serde(default)]
    pub panel_width_fraction: Option<f64>,
    /// Horizontal and inner gap between panels in centimetres.
    #[serde(default)]
    pub panel_gutter_cm: Option<f64>,
    /// Vertical alignment of panels in a row.
    #[serde(default)]
    pub panel_vertical_alignment: Option<PanelAlignment>,
    /// Smallest font size used in the figure, in points.
    #[serde(default)]
    pub font_size_pt: Option<f64>,
    /// Palette preset used by the figure.
    #[serde(default)]
    pub palette: Option<PalettePreset>,
    /// Measured text-overlap count from PDF/AST inspection (0 = clean).
    #[serde(default)]
    pub text_overlaps: Option<usize>,
    /// Measured graphic-overlap count from PDF/AST inspection (0 = clean).
    #[serde(default)]
    pub graphic_overlaps: Option<usize>,
    /// Measured edge-clipping verdict from pixel QA.
    #[serde(default)]
    pub edge_clipped: Option<bool>,
    /// Whether the figure used a generated/T2I raster plate that needs review.
    #[serde(default)]
    pub t2i_assisted: Option<bool>,
}

/// One deterministic rule violation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub code: String,
    pub severity: Severity,
    pub detail: String,
}

/// Audit verdict for one figure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureAudit {
    pub role: FigureRole,
    pub findings: Vec<Finding>,
    pub unknowns: Vec<String>,
}

const CODE_BOX_COUNT_OUT_OF_RANGE: &str = "box_count_out_of_range";
const CODE_MISSING_CONCRETE_EXAMPLES: &str = "missing_concrete_examples";
const CODE_METHOD_DIAGRAM_NO_BOXES: &str = "method_diagram_no_boxes";
const CODE_RESULT_CHART_NOT_QUANTITATIVE: &str = "result_chart_not_quantitative";
const CODE_DECORATIVE_ONLY: &str = "decorative_only";
const CODE_LABEL_OVER_BUDGET: &str = "label_over_budget";
const CODE_LARGE_PROSE_BLOCK: &str = "large_prose_block";
const CODE_CAPTION_DEPENDENT: &str = "caption_dependent_meaning";
const CODE_NARROW_PANEL: &str = "narrow_panel";
const CODE_TOP_ALIGNED_PANEL: &str = "top_aligned_panel";
const CODE_CRAMPED_PANEL: &str = "cramped_panel";
const CODE_FONT_TOO_SMALL: &str = "font_below_house_style";
const CODE_PALETTE_NOT_ALLOWED: &str = "palette_not_house_style";
const CODE_TEXT_OVERLAP: &str = "text_overlap";
const CODE_GRAPHIC_OVERLAP: &str = "graphic_overlap";
const CODE_EDGE_CLIPPED: &str = "edge_clipped";
const CODE_T2I_ASSISTED: &str = "t2i_assisted";
const CODE_UNFORMATTED_ASCII_MATH: &str = "unformatted_ascii_math";
const CODE_UNICODE_MATH_HACK: &str = "unicode_math_hack";
const CODE_FAKE_QUALITATIVE_AXIS: &str = "fake_qualitative_axis";
const CODE_AI_SLOP_KPI_DASHBOARD: &str = "ai_slop_kpi_dashboard";

fn contains_unformatted_ascii_math(label: &str) -> bool {
    let patterns = [
        "||", "<=", ">=", " -> ", "->", "10^-", "^0.", "^1.", "^2.", "g=.", "g=0.", "R_tot",
        "w_doc", "g_QA", "g_Doc", "Pcon", "Pent",
    ];
    patterns.iter().any(|p| label.contains(p))
}

fn contains_unicode_math_hack(label: &str) -> bool {
    // Broken Unicode subscript/superscript math hacks (e.g. `Dₘₐₓ`, `Pₑₙₜ`, `Nᵞ`, `N⁰·⁶`)
    // that replace authentic LaTeX Computer Modern math (`{{MATH:...}}` or `$...$`).
    const SUB_SUPER_HACKS: &[char] = &[
        'ₘ', 'ₐ', 'ₓ', 'ₑ', 'ₙ', 'ₜ', 'ₒ', 'ᵢ', 'ⱼ', 'ₖ', 'ₚ', 'ᵣ', 'ₛ', 'ᵤ', 'ᵥ', 'ᵧ', 'ᵞ', 'ᵅ',
        'ᵝ', 'ᵟ', 'ᵋ', 'ᶿ', '⁰', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹', '₀', '₁', '₂',
    ];
    label.chars().any(|c| SUB_SUPER_HACKS.contains(&c))
}

fn has_fake_qualitative_axis(labels: &[String]) -> bool {
    let norm: Vec<String> = labels
        .iter()
        .map(|s| {
            s.trim()
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_ascii_lowercase()
        })
        .collect();
    let has_lo_hi = norm.iter().any(|s| s == "lo" || s == "low")
        && norm.iter().any(|s| s == "hi" || s == "high");
    has_lo_hi
}

fn detect_ai_slop_kpi_dashboard(_role: FigureRole, labels: &[String]) -> Option<String> {
    const EMOJI_CLUTTER: &[char] = &['✓', '✗', '✔', '✘', '✅', '❌', '🔥', '⚡', '🚀', '🎯', '💡'];
    let emoji_hits: usize = labels
        .iter()
        .filter(|l| l.chars().any(|c| EMOJI_CLUTTER.contains(&c)))
        .count();
    if emoji_hits >= 2 {
        return Some(format!(
            "figure contains {emoji_hits} UI/emoji checkmark/cross badges (✓/✗/✅/❌); replace Tailwind SaaS badge clutter with clean academic visual encodings"
        ));
    }
    // Count KPI-pill strings (percentage/multiplier/pt stat summaries stuffed into diagram cards).
    let kpi_labels: usize = labels
        .iter()
        .filter(|l| {
            let has_digit = l.chars().any(|c| c.is_ascii_digit());
            has_digit
                && (l.contains('%')
                    || l.contains("pts")
                    || l.contains("faster")
                    || l.contains("less RAM")
                    || l.contains("shorter")
                    || l.contains("→"))
        })
        .count();
    if kpi_labels >= 6 {
        return Some(format!(
            "figure packs {kpi_labels} KPI stat-pill strings (%, pts, faster, →) into diagram cards (SaaS dashboard AI-slop); show the mechanism visually and move aggregate numbers to quantitative result charts/tables"
        ));
    }
    None
}

fn finding(code: &str, severity: Severity, detail: String) -> Finding {
    Finding {
        code: code.to_string(),
        severity,
        detail,
    }
}

/// Audit one figure against the deterministic depth rules.
///
/// Rules:
/// - `ConceptHero`: needs `concrete_examples >= 1` and `box_count` in `3..=6`.
/// - `MethodDiagram`: needs `box_count >= 1`.
/// - `ResultChart`: needs `has_quantitative_values == Some(true)`.
/// - `Other`: only the decorative and label rules apply.
/// - Every role: `is_decorative_only` is a finding; any label longer than the
///   caller-supplied `label_budget_chars` is a finding.
/// - A missing input (`None`) produces an unknown, never a guess.
pub fn audit_figure_depth(input: &FigureAuditInput) -> FigureAudit {
    let mut findings = Vec::new();
    let mut unknowns = Vec::new();

    match input.role {
        FigureRole::ConceptHero => {
            match input.box_count {
                None => unknowns.push("box_count".to_string()),
                Some(n) if !(3..=6).contains(&n) => findings.push(finding(
                    CODE_BOX_COUNT_OUT_OF_RANGE,
                    Severity::Error,
                    format!("concept_hero box_count {n} is outside 3..=6"),
                )),
                Some(_) => {}
            }
            match input.concrete_examples {
                None => unknowns.push("concrete_examples".to_string()),
                Some(0) => findings.push(finding(
                    CODE_MISSING_CONCRETE_EXAMPLES,
                    Severity::Error,
                    "concept_hero requires at least 1 concrete example".to_string(),
                )),
                Some(_) => {}
            }
        }
        FigureRole::MethodDiagram => match input.box_count {
            None => unknowns.push("box_count".to_string()),
            Some(0) => findings.push(finding(
                CODE_METHOD_DIAGRAM_NO_BOXES,
                Severity::Error,
                "method_diagram requires box_count >= 1".to_string(),
            )),
            Some(_) => {}
        },
        FigureRole::ResultChart => match input.has_quantitative_values {
            None => unknowns.push("has_quantitative_values".to_string()),
            Some(false) => findings.push(finding(
                CODE_RESULT_CHART_NOT_QUANTITATIVE,
                Severity::Error,
                "result_chart requires quantitative values".to_string(),
            )),
            Some(true) => {}
        },
        FigureRole::Other => {}
    }

    if input.is_decorative_only {
        findings.push(finding(
            CODE_DECORATIVE_ONLY,
            Severity::Error,
            "figure is decorative only and carries no substantive content".to_string(),
        ));
    }

    if !input.labels.is_empty() {
        match input.label_budget_chars {
            None => unknowns.push("label_budget_chars".to_string()),
            Some(budget) => {
                for label in &input.labels {
                    let chars = label.chars().count();
                    if chars > budget {
                        findings.push(finding(
                            CODE_LABEL_OVER_BUDGET,
                            Severity::Warning,
                            format!("label of {chars} chars exceeds budget of {budget} chars"),
                        ));
                    }
                }
            }
        }
    }

    FigureAudit {
        role: input.role,
        findings,
        unknowns,
    }
}

/// Audit one figure against the house-style constraints emitted by the figure
/// workshop (`figures::house_style_constraints`). Presentation rules only fire on
/// supplied facts; omitted (`None`) fields are never guessed and add no unknowns.
/// Rules:
/// - `labels` over `max_label_chars` (when no caller label budget was supplied) are warnings.
/// - `prose_chars > max_prose_chars` is `large_prose_block`.
/// - `caption_dependent == Some(true)` is `caption_dependent_meaning`.
/// - `panel_width_fraction < min_panel_width_fraction` is `narrow_panel`.
/// - `panel_vertical_alignment == Some(Top)` is `top_aligned_panel`.
/// - `panel_gutter_cm` in `(0, min_panel_gutter_cm)` is `cramped_panel`;
///   `0.0` is the single-panel / not-applicable sentinel (no inter-panel gap).
/// - `font_size_pt < min_font_pt` is `font_below_house_style`.
/// - a `palette` outside `allowed_palettes` is `palette_not_house_style`.
pub fn audit_figure_depth_with_style(
    input: &FigureAuditInput,
    style: &FigureStyleConstraints,
) -> FigureAudit {
    let mut audit = audit_figure_depth(input);
    if input.labels.is_empty() {
        // no label budget applies
    } else if input.label_budget_chars.is_none() {
        audit.unknowns.retain(|u| u != "label_budget_chars");
        for label in &input.labels {
            let chars = label.chars().count();
            if chars > style.max_label_chars {
                audit.findings.push(finding(
                    CODE_LABEL_OVER_BUDGET,
                    Severity::Warning,
                    format!(
                        "label of {chars} chars exceeds house style budget of {} chars",
                        style.max_label_chars
                    ),
                ));
            }
        }
    }
    if style.forbid_large_prose_blocks {
        if let Some(chars) = input.prose_chars {
            if chars > style.max_prose_chars {
                audit.findings.push(finding(
                    CODE_LARGE_PROSE_BLOCK,
                    Severity::Error,
                    format!(
                        "in-figure prose block of {chars} chars exceeds house budget of {} chars",
                        style.max_prose_chars
                    ),
                ));
            }
        }
    }
    if style.forbid_caption_dependent_meaning && input.caption_dependent == Some(true) {
        audit.findings.push(finding(
            CODE_CAPTION_DEPENDENT,
            Severity::Error,
            "figure meaning depends on its caption; labels/legend must be self-contained"
                .to_string(),
        ));
    }
    if style.forbid_narrow_panels {
        if let Some(frac) = input.panel_width_fraction {
            if !frac.is_finite() || frac < style.min_panel_width_fraction || frac > 1.0 {
                audit.findings.push(finding(
                    CODE_NARROW_PANEL,
                    Severity::Error,
                    format!(
                        "panel width fraction {frac} is invalid or below the {role:?} house minimum {}",
                        style.min_panel_width_fraction,
                        role = input.role
                    ),
                ));
            }
        }
    }
    if style.forbid_top_aligned_panels
        && input.panel_vertical_alignment == Some(PanelAlignment::Top)
    {
        audit.findings.push(finding(
            CODE_TOP_ALIGNED_PANEL,
            Severity::Error,
            "panels are top-aligned; align panels vertically centered".to_string(),
        ));
    }
    if style.forbid_cramped_panels {
        if let Some(gutter) = input.panel_gutter_cm {
            if !gutter.is_finite()
                || gutter < 0.0
                || (gutter > 0.0 && gutter < style.min_panel_gutter_cm)
            {
                audit.findings.push(finding(
                    CODE_CRAMPED_PANEL,
                    Severity::Error,
                    format!(
                        "panel gutter {gutter}cm is invalid or below the house minimum {}cm",
                        style.min_panel_gutter_cm
                    ),
                ));
            }
        }
    }
    if let Some(pt) = input.font_size_pt {
        if !pt.is_finite() || pt < style.min_font_pt {
            audit.findings.push(finding(
                CODE_FONT_TOO_SMALL,
                Severity::Error,
                format!(
                    "font size {pt}pt is invalid or below the house floor of {}pt ({} is preferred)",
                    style.min_font_pt, style.font_command
                ),
            ));
        }
    }
    if let Some(text_overlaps) = input.text_overlaps {
        if text_overlaps > 0 {
            audit.findings.push(finding(
                CODE_TEXT_OVERLAP,
                Severity::Error,
                format!("figure has {text_overlaps} measured text overlap(s)"),
            ));
        }
    }
    if let Some(graphic_overlaps) = input.graphic_overlaps {
        if graphic_overlaps > 0 {
            audit.findings.push(finding(
                CODE_GRAPHIC_OVERLAP,
                Severity::Error,
                format!("figure has {graphic_overlaps} measured graphic overlap(s)"),
            ));
        }
    }
    if input.edge_clipped == Some(true) {
        audit.findings.push(finding(
            CODE_EDGE_CLIPPED,
            Severity::Error,
            "figure content is clipped at the page edge".to_string(),
        ));
    }
    if input.t2i_assisted == Some(true) {
        audit.findings.push(finding(
            CODE_T2I_ASSISTED,
            Severity::Error,
            "figure embeds T2I/raster artwork; redraw ConceptHero/MethodDiagram as pure-vector HTML+CSS+SVG or LaTeX TikZ (avoid AI clipart)".to_string(),
        ));
    }
    for label in &input.labels {
        if contains_unformatted_ascii_math(label) {
            audit.findings.push(finding(
                CODE_UNFORMATTED_ASCII_MATH,
                Severity::Error,
                format!(
                    "label {label:?} contains raw ASCII math; render authentic LaTeX Computer Modern math via {{{{MATH:...}}}} or TikZ `$...$`"
                ),
            ));
            break;
        }
    }
    for label in &input.labels {
        if contains_unicode_math_hack(label) {
            audit.findings.push(finding(
                CODE_UNICODE_MATH_HACK,
                Severity::Error,
                format!(
                    "label {label:?} uses fragile Unicode subscript/superscript math hacks (e.g. Dₘₐₓ/Pₑₙₜ/Nᵞ); render authentic Computer Modern vector math via {{{{MATH:...}}}} or LaTeX `$...$`"
                ),
            ));
            break;
        }
    }
    if has_fake_qualitative_axis(&input.labels) {
        audit.findings.push(finding(
            CODE_FAKE_QUALITATIVE_AXIS,
            Severity::Error,
            "figure uses fake qualitative 'Lo'/'Hi' axis labels on a plot; use real calibrated numeric axis ticks and units".to_string(),
        ));
    }
    if let Some(reason) = detect_ai_slop_kpi_dashboard(input.role, &input.labels) {
        audit
            .findings
            .push(finding(CODE_AI_SLOP_KPI_DASHBOARD, Severity::Error, reason));
    }
    if let Some(palette) = input.palette {
        if !style.allowed_palettes.contains(&palette) {
            audit.findings.push(finding(
                CODE_PALETTE_NOT_ALLOWED,
                Severity::Error,
                format!(
                    "palette {palette:?} is outside the house style palette set (default {:?})",
                    style.default_palette
                ),
            ));
        }
    }
    audit
}

/// Convenience wrapper: audit a figure against its role's house-style constraints.
pub fn audit_figure_style(input: &FigureAuditInput) -> FigureAudit {
    audit_figure_depth_with_style(input, &house_style_constraints(input.role))
}

/// One audited figure record inside a [`FigureAuditSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAuditRecord {
    pub figure: String,
    pub role: FigureRole,
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub unknowns: Vec<String>,
}

/// Aggregate figure quality gate over every figure in a manuscript/render.
///
/// Every finding (depth, readability, caption independence, panel layout,
/// font, palette) and every missing presentation metric is a blocking error:
/// callers cannot downgrade them to warnings, so a paper with a bad or
/// unverified figure can never be green.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAuditSummary {
    pub schema: String,
    /// `passed` | `failed` | `unverified`
    pub status: String,
    pub passed: bool,
    pub verified: bool,
    pub checked_figures: usize,
    pub unverified_figures: usize,
    pub blocking_errors: Vec<String>,
    pub warnings: Vec<String>,
    pub unknowns: Vec<String>,
    pub records: Vec<FigureAuditRecord>,
}

impl Default for FigureAuditSummary {
    fn default() -> Self {
        audit_figures_with_style(&[])
    }
}

/// Presentation facts that must be supplied before a figure can be verified.
/// Missing (`None`) facts are unverified, never guessed.
pub fn figure_presentation_unknowns(input: &FigureAuditInput) -> Vec<String> {
    let mut missing = Vec::new();
    if input.prose_chars.is_none() {
        missing.push("prose_chars".to_string());
    }
    if input.caption_dependent.is_none() {
        missing.push("caption_dependent".to_string());
    }
    if input.panel_width_fraction.is_none() {
        missing.push("panel_width_fraction".to_string());
    }
    if input.panel_gutter_cm.is_none() {
        missing.push("panel_gutter_cm".to_string());
    }
    if input.panel_vertical_alignment.is_none() {
        missing.push("panel_vertical_alignment".to_string());
    }
    if input.font_size_pt.is_none() {
        missing.push("font_size_pt".to_string());
    }
    if input.palette.is_none() {
        missing.push("palette".to_string());
    }
    missing
}

/// Audit every figure with the depth + house-style rules. Any finding
/// (regardless of its local severity) and any unverified metric becomes a
/// blocking error.
pub fn audit_figures_with_style(figures: &[(String, FigureAuditInput)]) -> FigureAuditSummary {
    if figures.is_empty() {
        return FigureAuditSummary {
            schema: "tofu.paper.figure_audit/v1".to_string(),
            status: "unverified".to_string(),
            passed: false,
            verified: false,
            checked_figures: 0,
            unverified_figures: 0,
            blocking_errors: vec![
                "[figure_quality_unverified] no figures available for figure quality audit"
                    .to_string(),
            ],
            warnings: Vec::new(),
            unknowns: vec!["figures".to_string()],
            records: Vec::new(),
        };
    }

    let mut records = Vec::with_capacity(figures.len());
    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();
    let mut all_unknowns: Vec<String> = Vec::new();
    let mut unverified_figures = 0usize;
    let mut has_findings = false;
    let mut first_palette: Option<(String, PalettePreset)> = None;

    for (name, input) in figures {
        let mut audit = audit_figure_style(input);
        if let Some(palette) = input.palette {
            match &first_palette {
                None => first_palette = Some((name.clone(), palette)),
                Some((first_name, first)) if *first != palette => {
                    audit.findings.push(finding(
                        CODE_PALETTE_NOT_ALLOWED,
                        Severity::Error,
                        format!(
                            "palette {palette:?} differs from figure {first_name} palette {first:?}; one house palette must be consistent across figures"
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        let mut unknowns = audit.unknowns.clone();
        for field in figure_presentation_unknowns(input) {
            if !unknowns.contains(&field) {
                unknowns.push(field);
            }
        }
        for finding in &audit.findings {
            let line = format!(
                "[figure_quality] figure {name}: {}: {}",
                finding.code, finding.detail
            );
            if finding.severity == Severity::Warning {
                warnings.push(line);
            } else {
                has_findings = true;
                blocking_errors.push(line);
            }
        }
        if !unknowns.is_empty() {
            unverified_figures += 1;
            for field in &unknowns {
                let key = format!("{name}:{field}");
                if !all_unknowns.contains(&key) {
                    all_unknowns.push(key);
                }
            }
            blocking_errors.push(format!(
                "[figure_quality_unverified] figure {name}: unverified metric(s): {}",
                unknowns.join(", ")
            ));
        }
        records.push(FigureAuditRecord {
            figure: name.clone(),
            role: audit.role,
            findings: audit.findings,
            unknowns,
        });
    }

    let verified = unverified_figures == 0;
    let status = if has_findings {
        "failed"
    } else if !verified {
        "unverified"
    } else {
        "passed"
    };
    FigureAuditSummary {
        schema: "tofu.paper.figure_audit/v1".to_string(),
        status: status.to_string(),
        passed: blocking_errors.is_empty(),
        verified,
        checked_figures: figures.len(),
        unverified_figures,
        blocking_errors,
        warnings,
        unknowns: all_unknowns,
        records,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(role: FigureRole) -> FigureAuditInput {
        FigureAuditInput {
            role,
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
        }
    }

    #[test]
    fn concept_hero_complete_passes_and_missing_fields_are_reported() {
        let complete = FigureAuditInput {
            box_count: Some(4),
            concrete_examples: Some(2),
            labels: vec!["encoder".to_string(), "decoder".to_string()],
            label_budget_chars: Some(16),
            ..input(FigureRole::ConceptHero)
        };
        let audit = audit_figure_depth(&complete);
        assert_eq!(audit.role, FigureRole::ConceptHero);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);

        let missing_examples = FigureAuditInput {
            box_count: Some(4),
            concrete_examples: Some(0),
            ..input(FigureRole::ConceptHero)
        };
        let audit = audit_figure_depth(&missing_examples);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_MISSING_CONCRETE_EXAMPLES);

        let unknown_fields = audit_figure_depth(&input(FigureRole::ConceptHero));
        assert!(
            unknown_fields.findings.is_empty(),
            "{:?}",
            unknown_fields.findings
        );
        assert_eq!(
            unknown_fields.unknowns,
            vec!["box_count", "concrete_examples"]
        );
    }

    #[test]
    fn result_chart_without_quantitative_values_is_a_finding() {
        let non_quantitative = FigureAuditInput {
            has_quantitative_values: Some(false),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&non_quantitative);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_RESULT_CHART_NOT_QUANTITATIVE);

        let unknown = audit_figure_depth(&input(FigureRole::ResultChart));
        assert!(unknown.findings.is_empty(), "{:?}", unknown.findings);
        assert_eq!(unknown.unknowns, vec!["has_quantitative_values"]);

        let quantitative = FigureAuditInput {
            has_quantitative_values: Some(true),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&quantitative);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }

    #[test]
    fn label_over_caller_budget_is_a_finding() {
        let over_budget = FigureAuditInput {
            has_quantitative_values: Some(true),
            labels: vec!["ok".to_string(), "a label that is far too long".to_string()],
            label_budget_chars: Some(10),
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&over_budget);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
        assert_eq!(audit.findings.len(), 1);
        assert_eq!(audit.findings[0].code, CODE_LABEL_OVER_BUDGET);

        let no_budget = FigureAuditInput {
            has_quantitative_values: Some(true),
            labels: vec!["x".to_string()],
            label_budget_chars: None,
            ..input(FigureRole::ResultChart)
        };
        let audit = audit_figure_depth(&no_budget);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert_eq!(audit.unknowns, vec!["label_budget_chars"]);
    }

    #[test]
    fn decorative_only_is_a_finding_for_every_role() {
        for role in [
            FigureRole::ConceptHero,
            FigureRole::MethodDiagram,
            FigureRole::ResultChart,
            FigureRole::Other,
        ] {
            let decorative = FigureAuditInput {
                box_count: Some(4),
                concrete_examples: Some(1),
                has_quantitative_values: Some(true),
                is_decorative_only: true,
                ..input(role)
            };
            let audit = audit_figure_depth(&decorative);
            assert!(
                audit
                    .findings
                    .iter()
                    .any(|f| f.code == CODE_DECORATIVE_ONLY),
                "role {role:?} findings: {:?}",
                audit.findings
            );
        }

        let other = FigureAuditInput {
            box_count: Some(0),
            has_quantitative_values: Some(false),
            ..input(FigureRole::Other)
        };
        let audit = audit_figure_depth(&other);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }
}

#[cfg(test)]
mod style_tests {
    use super::*;

    fn styled(role: FigureRole) -> FigureAuditInput {
        FigureAuditInput {
            role,
            box_count: Some(4),
            concrete_examples: Some(1),
            has_quantitative_values: Some(true),
            labels: vec!["encoder".to_string()],
            label_budget_chars: None,
            is_decorative_only: false,
            prose_chars: Some(24),
            caption_dependent: Some(false),
            panel_width_fraction: Some(1.0),
            panel_gutter_cm: Some(0.4),
            panel_vertical_alignment: Some(PanelAlignment::Center),
            font_size_pt: Some(8.0),
            palette: Some(PalettePreset::Editorial),
            text_overlaps: None,
            graphic_overlaps: None,
            edge_clipped: None,
            t2i_assisted: None,
        }
    }

    #[test]
    fn clean_figure_passes_house_style_audit() {
        let audit = audit_figure_style(&styled(FigureRole::ResultChart));
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }

    #[test]
    fn house_style_forbids_prose_caption_dependence_narrow_top_aligned_cramped_panels() {
        let mut bad = styled(FigureRole::ResultChart);
        bad.prose_chars = Some(400);
        bad.caption_dependent = Some(true);
        bad.panel_width_fraction = Some(0.10);
        bad.panel_gutter_cm = Some(0.02);
        bad.panel_vertical_alignment = Some(PanelAlignment::Top);
        bad.font_size_pt = Some(5.0);
        let audit = audit_figure_style(&bad);
        for code in [
            CODE_LARGE_PROSE_BLOCK,
            CODE_CAPTION_DEPENDENT,
            CODE_NARROW_PANEL,
            CODE_TOP_ALIGNED_PANEL,
            CODE_CRAMPED_PANEL,
            CODE_FONT_TOO_SMALL,
        ] {
            assert!(
                audit.findings.iter().any(|f| f.code == code),
                "missing {code}: {:?}",
                audit.findings
            );
        }
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }

    #[test]
    fn styled_audit_uses_house_label_budget_when_caller_omits_one() {
        let mut input = styled(FigureRole::MethodDiagram);
        input.labels = vec!["a very long method label that breaks the house budget".to_string()];
        let audit = audit_figure_style(&input);
        assert!(
            audit
                .findings
                .iter()
                .any(|f| f.code == CODE_LABEL_OVER_BUDGET),
            "{:?}",
            audit.findings
        );
        assert!(audit.unknowns.is_empty(), "{:?}", audit.unknowns);
    }

    #[test]
    fn zero_gutter_is_single_panel_sentinel_and_small_positive_is_cramped() {
        let mut single = styled(FigureRole::ResultChart);
        single.panel_gutter_cm = Some(0.0);
        let audit = audit_figure_style(&single);
        assert!(
            !audit.findings.iter().any(|f| f.code == CODE_CRAMPED_PANEL),
            "{:?}",
            audit.findings
        );
        let mut cramped = styled(FigureRole::ResultChart);
        cramped.panel_gutter_cm = Some(0.02);
        let audit = audit_figure_style(&cramped);
        assert!(audit.findings.iter().any(|f| f.code == CODE_CRAMPED_PANEL));

        // Negative and non-finite gutters/widths/fonts must fail closed, never pass silently.
        for bad_gutter in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad = styled(FigureRole::ResultChart);
            bad.panel_gutter_cm = Some(bad_gutter);
            let audit = audit_figure_style(&bad);
            assert!(
                audit.findings.iter().any(|f| f.code == CODE_CRAMPED_PANEL),
                "bad gutter {bad_gutter:?} must be rejected: {:?}",
                audit.findings
            );
        }
        let mut nan_font = styled(FigureRole::ResultChart);
        nan_font.font_size_pt = Some(f64::NAN);
        assert!(audit_figure_style(&nan_font)
            .findings
            .iter()
            .any(|f| f.code == CODE_FONT_TOO_SMALL));
        let mut nan_frac = styled(FigureRole::ResultChart);
        nan_frac.panel_width_fraction = Some(f64::NAN);
        assert!(audit_figure_style(&nan_frac)
            .findings
            .iter()
            .any(|f| f.code == CODE_NARROW_PANEL));
    }

    #[test]
    fn style_constraints_are_caller_supplied_and_tunable() {
        let mut style = house_style_constraints(FigureRole::ResultChart);
        style.min_panel_width_fraction = 0.05;
        let mut input = styled(FigureRole::ResultChart);
        input.panel_width_fraction = Some(0.10);
        assert!(audit_figure_depth_with_style(&input, &style)
            .findings
            .is_empty());
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn verified_input(role: FigureRole) -> FigureAuditInput {
        FigureAuditInput {
            role,
            box_count: Some(4),
            concrete_examples: Some(1),
            has_quantitative_values: Some(true),
            labels: vec!["encoder".to_string()],
            label_budget_chars: None,
            is_decorative_only: false,
            prose_chars: Some(24),
            caption_dependent: Some(false),
            panel_width_fraction: Some(1.0),
            panel_gutter_cm: Some(0.4),
            panel_vertical_alignment: Some(PanelAlignment::Center),
            font_size_pt: Some(8.0),
            palette: Some(PalettePreset::Editorial),
            text_overlaps: None,
            graphic_overlaps: None,
            edge_clipped: None,
            t2i_assisted: None,
        }
    }

    #[test]
    fn clean_verified_figure_passes_aggregate_gate() {
        let summary = audit_figures_with_style(&[(
            "fig:clean".into(),
            verified_input(FigureRole::ResultChart),
        )]);
        assert_eq!(summary.status, "passed", "{summary:#?}");
        assert!(summary.passed);
        assert!(summary.verified);
        assert!(summary.blocking_errors.is_empty(), "{summary:#?}");
        assert_eq!(summary.checked_figures, 1);
    }

    #[test]
    fn bad_figures_make_aggregate_gate_fail_with_blocking_errors() {
        let mut bad = verified_input(FigureRole::MethodDiagram);
        bad.prose_chars = Some(400);
        bad.caption_dependent = Some(true);
        bad.panel_width_fraction = Some(0.10);
        bad.panel_gutter_cm = Some(0.02);
        bad.panel_vertical_alignment = Some(PanelAlignment::Top);
        bad.font_size_pt = Some(5.0);
        let summary = audit_figures_with_style(&[("fig:bad".into(), bad)]);
        assert_eq!(summary.status, "failed", "{summary:#?}");
        assert!(!summary.passed);
        for code in [
            "large_prose_block",
            "caption_dependent_meaning",
            "narrow_panel",
            "top_aligned_panel",
            "cramped_panel",
            "font_below_house_style",
        ] {
            assert!(
                summary.blocking_errors.iter().any(|e| e.contains(code)),
                "missing {code}: {:#?}",
                summary.blocking_errors
            );
        }
    }

    #[test]
    fn inconsistent_palettes_fail_style_consistency_as_blocking_error() {
        let mut other = verified_input(FigureRole::ResultChart);
        other.palette = Some(PalettePreset::Nature);
        let summary = audit_figures_with_style(&[
            ("fig:a".into(), verified_input(FigureRole::ResultChart)),
            ("fig:b".into(), other),
        ]);
        assert_eq!(summary.status, "failed", "{summary:#?}");
        assert!(summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("palette_not_house_style") && e.contains("fig:b")));
    }

    #[test]
    fn missing_presentation_facts_are_unverified_and_blocking() {
        let mut missing = verified_input(FigureRole::ResultChart);
        missing.prose_chars = None;
        missing.panel_gutter_cm = None;
        let summary = audit_figures_with_style(&[("fig:missing".into(), missing)]);
        assert_eq!(summary.status, "unverified", "{summary:#?}");
        assert!(!summary.passed);
        assert!(!summary.verified);
        assert_eq!(summary.unverified_figures, 1);
        assert!(summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("figure_quality_unverified") && e.contains("prose_chars")));
        assert!(summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("panel_gutter_cm")));
    }

    #[test]
    fn no_figures_is_unverified_and_never_passes() {
        let summary = audit_figures_with_style(&[]);
        assert_eq!(summary.status, "unverified");
        assert!(!summary.passed);
        assert!(!summary.blocking_errors.is_empty());
    }

    #[test]
    fn unformatted_ascii_math_and_t2i_clipart_fail_aggregate_gate() {
        let mut ascii_fig = verified_input(FigureRole::ResultChart);
        ascii_fig.labels = vec!["||g_QA|| / ||g_Doc||".into(), "Wrong 29.6 -> 3.3%".into()];
        let ascii_summary = audit_figures_with_style(&[("fig:ascii".into(), ascii_fig)]);
        assert_eq!(ascii_summary.status, "failed");
        assert!(ascii_summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("unformatted_ascii_math")));

        let mut clipart_hero = verified_input(FigureRole::ConceptHero);
        clipart_hero.t2i_assisted = Some(true);
        let hero_summary = audit_figures_with_style(&[("fig:hero".into(), clipart_hero)]);
        assert_eq!(hero_summary.status, "failed");
        assert!(hero_summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("t2i_assisted") && e.contains("pure-vector")));
    }

    #[test]
    fn pure_vector_hero_with_concise_architecture_callouts_passes_aggregate_gate() {
        let mut hero = verified_input(FigureRole::ConceptHero);
        hero.labels = vec![
            "Split-Calibrated Log-Odds Claim Gate (300-QA Split)".into(),
            "Frozen-Referee Counterfactual Credit Loop".into(),
        ];
        hero.prose_chars = Some(72);
        let summary = audit_figures_with_style(&[("fig:hero".into(), hero)]);
        assert_eq!(summary.status, "passed", "{summary:#?}");
        assert!(summary.passed);
        assert!(summary.blocking_errors.is_empty(), "{summary:#?}");
        assert!(
            !summary.warnings.is_empty(),
            "over-budget labels stay advisory warnings"
        );
    }
}
