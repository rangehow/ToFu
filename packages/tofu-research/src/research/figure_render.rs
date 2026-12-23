//! Deterministic HTML/SVG -> vector PDF figure rendering workshop.
//!
//! Turns a self-contained HTML or SVG figure plus a typed layout request
//! (page width, optional height, margins, DPI/scale, palette, font family,
//! base size and minimum effective font) into a vector PDF for LaTeX and
//! returns a machine-readable receipt.
//!
//! Backends are the first verified local converter found:
//! - SVG: `rsvg-convert`, `inkscape`, `mutool`, then Chromium headless shell.
//! - HTML: Chromium headless shell only; without one a structured
//!   `unsupported_backend` error is returned.
//!
//! Rendering is fail-closed: unavailable converter, rejected source (prose
//! block, declared font below the minimum, script or external resource),
//! renderer failure and invalid output each return a typed
//! [`FigureRenderError`]; no empty or partial PDF is published. Output is
//! written atomically (sibling temp file + rename) and Chromium PDF
//! timestamps are normalized so identical inputs produce identical bytes.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Minimum effective font floor in PDF points (TeX `\tiny` floor used by the
/// paper visual geometry audit).
pub const MIN_EFFECTIVE_FONT_PT: f64 = 4.5;
/// Maximum words in one figure text block before it counts as prose.
pub const MAX_FIGURE_BLOCK_WORDS: usize = 24;
/// Conversion constants shared by layout and validation.
pub const MM_PER_INCH: f64 = 25.4;
pub const PT_PER_INCH: f64 = 72.0;
pub const PT_PER_MM: f64 = PT_PER_INCH / MM_PER_INCH;
/// Bounded wall-clock deadline for one converter subprocess.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SUBPROCESS_BYTES: usize = 1_048_576;
const POLL_MS: u64 = 10;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Figure source payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FigureInput {
    /// Self-contained SVG document or snippet.
    Svg { content: String },
    /// Self-contained HTML document or fragment.
    Html { content: String },
}

impl FigureInput {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Svg { .. } => "svg",
            Self::Html { .. } => "html",
        }
    }

    pub fn content(&self) -> &str {
        match self {
            Self::Svg { content } | Self::Html { content } => content,
        }
    }
}

/// Page margins in millimetres.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct FigureMargins {
    #[serde(default)]
    pub top_mm: f64,
    #[serde(default)]
    pub right_mm: f64,
    #[serde(default)]
    pub bottom_mm: f64,
    #[serde(default)]
    pub left_mm: f64,
}

impl FigureMargins {
    pub const fn zero() -> Self {
        Self {
            top_mm: 0.0,
            right_mm: 0.0,
            bottom_mm: 0.0,
            left_mm: 0.0,
        }
    }

    pub const fn uniform(mm: f64) -> Self {
        Self {
            top_mm: mm,
            right_mm: mm,
            bottom_mm: mm,
            left_mm: mm,
        }
    }
}

/// Typed rendering request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureRenderRequest {
    pub input: FigureInput,
    /// Destination PDF path; written atomically and replaced only on success.
    pub output_path: String,
    /// Page width in millimetres.
    pub width_mm: f64,
    /// Page height in millimetres. Optional for SVG (derived from root
    /// width/height or viewBox aspect ratio); required for HTML.
    #[serde(default)]
    pub height_mm: Option<f64>,
    /// Device scale / DPI hint propagated to the renderer (`scale` wins).
    #[serde(default)]
    pub dpi: Option<f64>,
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub margins_mm: Option<FigureMargins>,
    /// Palette preset name (`editorial`, `okabe_ito`, `nature`, `acl`).
    #[serde(default)]
    pub palette: Option<String>,
    /// Base font family propagated into the generated stylesheet.
    #[serde(default)]
    pub font_family: Option<String>,
    /// Base font size in points (`>= min_font_pt`).
    #[serde(default)]
    pub base_font_size_pt: Option<f64>,
    /// Minimum effective font size in points (defaults to
    /// [`MIN_EFFECTIVE_FONT_PT`]).
    #[serde(default)]
    pub min_font_pt: Option<f64>,
    /// Explicit renderer executable override (pins a verified backend or
    /// surfaces an explicit renderer failure).
    #[serde(default)]
    pub renderer_path: Option<String>,
}

/// Structured, machine-readable render failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureRenderError {
    /// Stable machine-readable error code.
    pub code: String,
    /// Human-actionable message.
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tried: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
}

impl FigureRenderError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            backend: None,
            tried: Vec::new(),
            exit_status: None,
        }
    }

    pub fn with_backend(mut self, backend: impl Into<String>) -> Self {
        self.backend = Some(backend.into());
        self
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| self.message.clone())
    }
}

impl fmt::Display for FigureRenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for FigureRenderError {}

/// One deterministic house-style audit finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureAuditFinding {
    pub code: String,
    pub severity: String,
    pub detail: String,
}

/// House-style audit verdict attached to the render receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FigureHouseStyleAudit {
    pub passed: bool,
    pub findings: Vec<FigureAuditFinding>,
}

impl FigureHouseStyleAudit {
    fn from_findings(findings: Vec<FigureAuditFinding>) -> Self {
        let passed = !findings.iter().any(|f| f.severity == "error");
        Self { passed, findings }
    }
}

/// Real browser DOM geometry, collision & aesthetic restraint audit produced by
/// Headless Chromium via `getBoundingClientRect()` / `getComputedStyle()` prior to PDF publication.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DomLayoutAudit {
    pub active: bool,
    pub passed: bool,
    pub viewport_px: [u32; 2],
    pub checked_nodes: usize,
    pub clipped_count: usize,
    pub overlap_pair_count: usize,
    pub overflow_count: usize,
    #[serde(default)]
    pub pastel_card_count: usize,
    #[serde(default)]
    pub chromatic_hue_families: usize,
    #[serde(default)]
    pub arrow_misaligned_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_font_pt: Option<f64>,
    #[serde(default)]
    pub findings: Vec<String>,
}

/// One extracted vector element from a laid-out Chromium DOM/SVG figure,
/// expressed in exact PDF points (`1pt = 1/72in`) for native editable PPTX export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FigureVectorElement {
    Shape {
        id: String,
        /// `"rect"` | `"roundRect"` | `"ellipse"` | `"custom"`
        shape_name: String,
        bounds_pt: [f64; 4],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        corner_radius_pt: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill_hex: Option<String>,
        #[serde(default = "default_alpha_one")]
        fill_alpha: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stroke_hex: Option<String>,
        #[serde(default)]
        stroke_width_pt: f64,
        /// `"solid"` | `"dashed"` | `"dotted"`
        #[serde(default)]
        stroke_style: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        svg_path: Option<String>,
    },
    Connector {
        id: String,
        points_pt: Vec<[f64; 2]>,
        stroke_hex: String,
        stroke_width_pt: f64,
        #[serde(default)]
        stroke_style: String,
        #[serde(default)]
        arrow_start: String,
        #[serde(default)]
        arrow_end: String,
    },
    Text {
        id: String,
        bounds_pt: [f64; 4],
        text: String,
        font_family: String,
        font_size_pt: f64,
        bold: bool,
        italic: bool,
        color_hex: String,
        align: String,
    },
    SvgAsset {
        id: String,
        bounds_pt: [f64; 4],
        svg_markup: String,
    },
}

fn default_alpha_one() -> f64 {
    1.0
}

/// Complete laid-out pure-vector scene extracted from a figure in exact print points.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FigureVectorScene {
    pub width_pt: f64,
    pub height_pt: f64,
    pub background_hex: String,
    #[serde(default)]
    pub elements: Vec<FigureVectorElement>,
}

/// Machine-readable rendering receipt returned alongside the PDF path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureRenderReceipt {
    pub ok: bool,
    pub pdf_path: String,
    pub source_kind: String,
    pub backend: String,
    pub renderer: String,
    pub bytes: u64,
    pub page_count: usize,
    pub page_size_pt: [f64; 2],
    pub page_size_mm: [f64; 2],
    pub margins_mm: FigureMargins,
    pub palette: String,
    pub font_family: String,
    pub base_font_size_pt: f64,
    pub min_font_pt: f64,
    pub scale: f64,
    pub pdf_sha256: String,
    pub house_style_audit: FigureHouseStyleAudit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_layout_audit: Option<DomLayoutAudit>,
}

impl FigureRenderReceipt {
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[derive(Debug, Clone)]
struct ResolvedLayout {
    width_mm: f64,
    height_mm: f64,
    margins: FigureMargins,
    palette: String,
    palette_colors: Vec<(&'static str, &'static str)>,
    font_family: String,
    base_font_size_pt: f64,
    min_font_pt: f64,
    scale: f64,
}

const PALETTE_NAMES: &[&str] = &[
    "editorial",
    "okabe_ito",
    "okabe-ito",
    "colorblind",
    "nature",
    "npg",
    "nature_npg",
    "acl",
    "acl_classic",
    "acl-classic",
    "acl_main",
];

fn finding(code: &str, detail: impl Into<String>) -> FigureAuditFinding {
    FigureAuditFinding {
        code: code.to_string(),
        severity: "error".to_string(),
        detail: detail.into(),
    }
}

fn clean_token(raw: &str, what: &str) -> Result<String, FigureRenderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("{what} must not be empty"),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | ',' | '.'))
    {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("{what} contains unsupported characters: {trimmed:?}"),
        ));
    }
    Ok(trimmed.to_string())
}

fn resolve_palette(
    raw: Option<&str>,
) -> Result<(String, Vec<(&'static str, &'static str)>), FigureRenderError> {
    let Some(name) = raw else {
        let preset = crate::research::figures::PalettePreset::Editorial;
        return Ok(("editorial".to_string(), preset.series_colors().to_vec()));
    };
    let trimmed = name.trim().to_lowercase();
    if !PALETTE_NAMES.contains(&trimmed.as_str()) {
        return Err(FigureRenderError::new(
            "unknown_palette",
            format!(
                "unknown palette {trimmed:?}; expected one of editorial, okabe_ito, nature, acl"
            ),
        ));
    }
    let preset = crate::research::figures::PalettePreset::from_name(Some(&trimmed));
    let canonical = match preset {
        crate::research::figures::PalettePreset::Editorial => "editorial",
        crate::research::figures::PalettePreset::OkabeIto => "okabe_ito",
        crate::research::figures::PalettePreset::Nature => "nature",
        crate::research::figures::PalettePreset::Acl => "acl",
    };
    Ok((canonical.to_string(), preset.series_colors().to_vec()))
}

fn parse_length_mm(value: f64, unit: Option<&str>) -> f64 {
    match unit.unwrap_or("px").to_ascii_lowercase().as_str() {
        "pt" => value * MM_PER_INCH / PT_PER_INCH,
        "mm" => value,
        "cm" => value * 10.0,
        "in" => value * MM_PER_INCH,
        _ => value * MM_PER_INCH / 96.0,
    }
}

fn parse_svg_attr(tag: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r#"(?is)\b{}\s*=\s*["']([^"']*)["']"#,
        regex::escape(name)
    ))
    .ok()?;
    re.captures(tag).map(|c| c[1].trim().to_string())
}

fn parse_svg_length_mm(raw: &str) -> Option<f64> {
    let re = regex::Regex::new(r"(?i)^\s*([0-9]+(?:\.[0-9]+)?)\s*(pt|px|mm|cm|in)?\s*$").ok()?;
    let cap = re.captures(raw)?;
    let value: f64 = cap[1].parse().ok()?;
    let unit = cap.get(2).map(|m| m.as_str());
    let mm = parse_length_mm(value, unit);
    (mm.is_finite() && mm > 0.0).then_some(mm)
}

fn svg_intrinsic_size(content: &str) -> Option<(f64, f64)> {
    let re = regex::Regex::new(r"(?is)<svg\b[^>]*>").ok()?;
    let tag = re.find(content)?.as_str();
    let width = parse_svg_attr(tag, "width").and_then(|v| parse_svg_length_mm(&v));
    let height = parse_svg_attr(tag, "height").and_then(|v| parse_svg_length_mm(&v));
    if let (Some(w), Some(h)) = (width, height) {
        return Some((w, h));
    }
    let vb_re = regex::Regex::new(
        r#"(?i)\bviewBox\s*=\s*["']\s*[-0-9.eE+]+\s+[-0-9.eE+]+\s+([0-9.eE+]+)\s+([0-9.eE+]+)\s*["']"#,
    )
    .ok()?;
    let cap = vb_re.captures(tag)?;
    let vbw: f64 = cap[1].parse().ok()?;
    let vbh: f64 = cap[2].parse().ok()?;
    if vbw > 0.0 && vbh > 0.0 {
        Some((vbw / 96.0 * MM_PER_INCH, vbh / 96.0 * MM_PER_INCH))
    } else {
        None
    }
}

fn resolve_layout(req: &FigureRenderRequest) -> Result<ResolvedLayout, FigureRenderError> {
    if !req.width_mm.is_finite() || req.width_mm <= 0.0 || req.width_mm > 2000.0 {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!(
                "width_mm must be finite and in (0, 2000], got {}",
                req.width_mm
            ),
        ));
    }
    let height_mm = match req.height_mm {
        Some(h) => h,
        None => match &req.input {
            FigureInput::Svg { content } => {
                let (iw, ih) = svg_intrinsic_size(content).ok_or_else(|| {
                    FigureRenderError::new(
                        "missing_height",
                        "height_mm is absent and the SVG root declares neither width/height nor viewBox",
                    )
                })?;
                req.width_mm * (ih / iw)
            }
            FigureInput::Html { .. } => {
                return Err(FigureRenderError::new(
                    "missing_height",
                    "height_mm is required for an HTML figure request",
                ))
            }
        },
    };
    if !height_mm.is_finite() || height_mm <= 0.0 || height_mm > 2000.0 {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("height_mm must be finite and in (0, 2000], got {height_mm}"),
        ));
    }
    let margins = req.margins_mm.unwrap_or_default();
    for (name, value) in [
        ("top_mm", margins.top_mm),
        ("right_mm", margins.right_mm),
        ("bottom_mm", margins.bottom_mm),
        ("left_mm", margins.left_mm),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(FigureRenderError::new(
                "invalid_request",
                format!("margins {name} must be finite and non-negative, got {value}"),
            ));
        }
    }
    if margins.left_mm + margins.right_mm >= req.width_mm
        || margins.top_mm + margins.bottom_mm >= height_mm
    {
        return Err(FigureRenderError::new(
            "invalid_request",
            "margins consume the whole figure page; no content box remains",
        ));
    }
    let (palette, palette_colors) = resolve_palette(req.palette.as_deref())?;
    let font_family = clean_token(
        req.font_family.as_deref().unwrap_or("DejaVu Sans"),
        "font_family",
    )?;
    let min_font_pt = req.min_font_pt.unwrap_or(MIN_EFFECTIVE_FONT_PT);
    if !min_font_pt.is_finite() || min_font_pt < MIN_EFFECTIVE_FONT_PT {
        return Err(FigureRenderError::new(
            "tiny_font_constraint",
            format!(
                "min_font_pt {min_font_pt} is below the legible floor {MIN_EFFECTIVE_FONT_PT}pt"
            ),
        ));
    }
    let base_font_size_pt = req.base_font_size_pt.unwrap_or(10.0);
    if !base_font_size_pt.is_finite() || base_font_size_pt < min_font_pt || base_font_size_pt > 72.0
    {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("base_font_size_pt {base_font_size_pt} must be in [{min_font_pt}, 72]"),
        ));
    }
    let scale = match (req.scale, req.dpi) {
        (Some(s), _) => s,
        (None, Some(dpi)) => dpi / PT_PER_INCH,
        (None, None) => 1.0,
    };
    if !scale.is_finite() || !(0.25..=16.0).contains(&scale) {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("scale must be finite and in [0.25, 16], got {scale}"),
        ));
    }
    Ok(ResolvedLayout {
        width_mm: req.width_mm,
        height_mm,
        margins,
        palette,
        palette_colors,
        font_family,
        base_font_size_pt,
        min_font_pt,
        scale,
    })
}

fn declared_font_sizes_pt(content: &str, base_font_size_pt: f64) -> Vec<(f64, String)> {
    let Ok(re) = regex::Regex::new(
        r#"(?i)font-size\s*[:=]\s*["']?\s*([0-9]+(?:\.[0-9]+)?)\s*(pt|px|mm|cm|in|em|rem)?"#,
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for cap in re.captures_iter(content) {
        let Ok(value) = cap[1].parse::<f64>() else {
            continue;
        };
        let unit = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let pt = match unit.to_ascii_lowercase().as_str() {
            "pt" => value,
            "px" => value * 0.75,
            "mm" => value * PT_PER_MM,
            "cm" => value * PT_PER_MM * 10.0,
            "in" => value * PT_PER_INCH,
            "em" | "rem" => value * base_font_size_pt,
            // SVG unitless font sizes are user units (CSS px).
            "" => value * 0.75,
            _ => value,
        };
        out.push((pt, cap[0].to_string()));
    }
    out
}

fn decode_entities(raw: &str) -> String {
    raw.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn strip_tags(raw: &str) -> String {
    let Ok(re) = regex::Regex::new(r"(?s)<[^>]*>") else {
        return raw.to_string();
    };
    decode_entities(&re.replace_all(raw, " "))
}

fn visible_text_blocks(input: &FigureInput) -> Vec<String> {
    let content = input.content();
    let cleaned = {
        let Ok(style_re) =
            regex::Regex::new(r"(?is)<style\b[^>]*>.*?</style>|<script\b[^>]*>.*?</script>")
        else {
            return Vec::new();
        };
        let Ok(comment_re) = regex::Regex::new(r"(?s)<!--.*?-->") else {
            return Vec::new();
        };
        comment_re
            .replace_all(&style_re.replace_all(content, " "), " ")
            .into_owned()
    };
    let mut blocks = Vec::new();
    match input {
        FigureInput::Svg { .. } => {
            let Ok(re) = regex::Regex::new(r"(?is)<text\b[^>]*>(.*?)</text>") else {
                return Vec::new();
            };
            for cap in re.captures_iter(&cleaned) {
                let text = strip_tags(&cap[1]);
                let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !trimmed.is_empty() {
                    blocks.push(trimmed);
                }
            }
        }
        FigureInput::Html { .. } => {
            let Ok(block_re) = regex::Regex::new(
                r"(?is)</?(?:p|div|li|ul|ol|h[1-6]|section|article|header|footer|figure|figcaption|blockquote|table|tr|td|th|br|svg|text|tspan)\b[^>]*>",
            ) else {
                return Vec::new();
            };
            let split = block_re.replace_all(&cleaned, "\n");
            for line in split.lines() {
                let text = strip_tags(line);
                let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !trimmed.is_empty() {
                    blocks.push(trimmed);
                }
            }
        }
    }
    blocks
}

fn prose_reason(block: &str) -> Option<String> {
    let words: Vec<&str> = block.split_whitespace().collect();
    if words.len() > MAX_FIGURE_BLOCK_WORDS {
        return Some(format!(
            "text block has {} words (limit {MAX_FIGURE_BLOCK_WORDS}); figures carry labels, not prose: {:?}",
            words.len(),
            block.chars().take(80).collect::<String>()
        ));
    }
    if let Ok(sentence_re) = regex::Regex::new(r#"[.!?](?:["')\]]*)\s+[A-Z]"#) {
        if sentence_re.is_match(block) {
            return Some(format!(
                "text block contains multiple sentences; figures carry labels, not prose: {:?}",
                block.chars().take(80).collect::<String>()
            ));
        }
    }
    None
}

/// Audit a figure source against deterministic house-style constraints.
/// Returns error findings (empty means accepted).
pub fn audit_figure_source(
    input: &FigureInput,
    min_font_pt: f64,
    base_font_size_pt: f64,
) -> Vec<FigureAuditFinding> {
    let mut findings = Vec::new();
    let content = input.content();
    if content.trim().is_empty() {
        findings.push(finding("empty_source", "figure source content is empty"));
        return findings;
    }
    let security_patterns: &[(&str, &str, &str)] = &[
        (
            "script_forbidden",
            r"(?i)<\s*script\b",
            "contains a <script> element",
        ),
        (
            "event_handler_forbidden",
            r"(?i)\son[a-z]+\s*=",
            "contains an inline event handler",
        ),
        (
            "embedded_frame_forbidden",
            r"(?i)<\s*(?:iframe|object|embed)\b",
            "contains an iframe/object/embed element",
        ),
        (
            "external_resource_forbidden",
            r#"(?i)(?:href|src)\s*=\s*["']?\s*(?:https?:)?//"#,
            "references an external URL",
        ),
        (
            "external_css_forbidden",
            r#"(?i)(?:@import\b|url\(\s*["']?\s*(?:https?:)?//)"#,
            "imports external CSS/resources",
        ),
    ];
    for &(code, pattern, detail) in security_patterns {
        if let Ok(re) = regex::Regex::new(pattern) {
            if re.is_match(content) {
                findings.push(finding(code, detail));
            }
        }
    }
    for (size_pt, raw) in declared_font_sizes_pt(content, base_font_size_pt) {
        if size_pt < min_font_pt {
            findings.push(finding(
                "tiny_font",
                format!("declared {raw:?} resolves to {size_pt:.2}pt, below the {min_font_pt:.2}pt floor"),
            ));
            break;
        }
    }
    for block in visible_text_blocks(input) {
        if let Some(reason) = prose_reason(&block) {
            findings.push(finding("prose_block", reason));
            break;
        }
    }
    findings.extend(audit_figure_aesthetic_restraint(content));
    findings
}

fn parse_hex_color(hex: &str) -> Option<(f64, f64, f64)> {
    let h = hex.trim().trim_start_matches('#');
    if h.len() == 3 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&h[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&h[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&h[2..3], 16).ok()? * 17;
        Some((r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0))
    } else if h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&h[0..2], 16).ok()?;
        let g = u8::from_str_radix(&h[2..4], 16).ok()?;
        let b = u8::from_str_radix(&h[4..6], 16).ok()?;
        Some((r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0))
    } else {
        None
    }
}

fn rgb_to_hsl(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - r).abs() < 1e-6 {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < 1e-6 {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h *= 60.0;
    (h, s, l)
}

/// Quantize a chromatic hue (degrees) into 6 coarse perceptual families:
/// 0=red/terracotta, 1=amber/gold, 2=green/teal, 3=cyan/blue, 4=indigo/violet, 5=magenta.
fn hue_family_bucket(h: f64) -> usize {
    let h = h.rem_euclid(360.0);
    if !(25.0..335.0).contains(&h) {
        0
    } else if h < 75.0 {
        1
    } else if h < 175.0 {
        2
    } else if h < 235.0 {
        3
    } else if h < 290.0 {
        4
    } else {
        5
    }
}

fn rgb_chroma(r: f64, g: f64, b: f64) -> f64 {
    r.max(g).max(b) - r.min(g).min(b)
}

/// Deterministic aesthetic restraint & anti-AI-pastel-card audit over HTML/SVG figure sources.
///
/// Rejects two hallmark AI-generated SaaS/Tailwind figure failure modes while permitting
/// subtle ultra-low-chroma Morandi macro-stage backdrop zones (RGB chroma < 0.045, e.g.
/// `#F1F5F9`, `#EEF5F2`, `#F8F5F0`, `#F4F2F8`) used in ACL/NeurIPS Oral architectural figures:
/// 1. `ai_pastel_card_mosaic`: stacking >= 5 vivid pastel-tinted containers (RGB chroma >= 0.045,
///    lightness 0.84..0.985, saturation >= 0.25) or >= 4 tinted pastel boxes spanning >= 3 chromatic
///    hue families (e.g. `#EFF6FF`, `#FEF2F2`, `#FFFBEB`, `#F0FDFA`, `#CCFBF1`, `#E0E7FF`).
/// 2. `excessive_accent_palette`: using >= 4 distinct chromatic hue families (RGB chroma >= 0.045)
///    in one diagram.
pub fn audit_figure_aesthetic_restraint(content: &str) -> Vec<FigureAuditFinding> {
    let mut out = Vec::new();
    // Strip embedded tiny 24x24 duotone icons (`<svg class="fs-ico"...>...</svg>`) so icon washes
    // do not count as container cards.
    let stripped = if let Ok(re_ico) = regex::Regex::new(
        r#"(?is)<svg\b[^>]*class\s*=\s*["'][^"']*fs-ico[^"']*["'][^>]*>.*?</svg>"#,
    ) {
        re_ico.replace_all(content, " ").into_owned()
    } else {
        content.to_string()
    };

    let mut pastel_card_count = 0usize;
    let mut pastel_hues = std::collections::BTreeSet::new();
    let mut chromatic_hues = std::collections::BTreeSet::new();

    // 1. Inspect SVG `<rect ... fill="#...">` containers (skip tiny rects <= 16px such as legend swatches/markers).
    if let Ok(re_rect) = regex::Regex::new(r"(?is)<rect\b[^>]*>") {
        for m in re_rect.find_iter(&stripped) {
            let tag = m.as_str();
            let w_ok = parse_svg_attr(tag, "width")
                .and_then(|s| {
                    s.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
                        .parse::<f64>()
                        .ok()
                })
                .map(|w| w >= 20.0)
                .unwrap_or(true);
            let h_ok = parse_svg_attr(tag, "height")
                .and_then(|s| {
                    s.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
                        .parse::<f64>()
                        .ok()
                })
                .map(|h| h >= 14.0)
                .unwrap_or(true);
            if let Some(fill) = parse_svg_attr(tag, "fill") {
                if let Some((r, g, b)) = parse_hex_color(&fill) {
                    let chroma = rgb_chroma(r, g, b);
                    let (h, s, l) = rgb_to_hsl(r, g, b);
                    if chroma >= 0.045 && s >= 0.22 && (0.18..=0.985).contains(&l) {
                        chromatic_hues.insert(hue_family_bucket(h));
                    }
                    if w_ok && h_ok && chroma >= 0.045 && s >= 0.25 && (0.84..=0.985).contains(&l) {
                        pastel_card_count += 1;
                        pastel_hues.insert(hue_family_bucket(h));
                    }
                }
            }
            if let Some(stroke) = parse_svg_attr(tag, "stroke") {
                if let Some((r, g, b)) = parse_hex_color(&stroke) {
                    let chroma = rgb_chroma(r, g, b);
                    let (h, s, l) = rgb_to_hsl(r, g, b);
                    if chroma >= 0.045 && s >= 0.25 && (0.18..=0.92).contains(&l) {
                        chromatic_hues.insert(hue_family_bucket(h));
                    }
                }
            }
        }
    }

    // 2. Inspect CSS `background` / `background-color` hex fills on HTML cards/boxes.
    if let Ok(re_bg) =
        regex::Regex::new(r"(?i)background(?:-color)?\s*:\s*(#[0-9a-f]{3}(?:[0-9a-f]{3})?)\b")
    {
        for cap in re_bg.captures_iter(&stripped) {
            if let Some((r, g, b)) = parse_hex_color(&cap[1]) {
                let chroma = rgb_chroma(r, g, b);
                let (h, s, l) = rgb_to_hsl(r, g, b);
                if chroma >= 0.045 && s >= 0.22 && (0.18..=0.985).contains(&l) {
                    chromatic_hues.insert(hue_family_bucket(h));
                }
                if chroma >= 0.045 && s >= 0.25 && (0.84..=0.985).contains(&l) {
                    pastel_card_count += 1;
                    pastel_hues.insert(hue_family_bucket(h));
                }
            }
        }
    }

    if pastel_card_count >= 5 || (pastel_card_count >= 4 && pastel_hues.len() >= 3) {
        out.push(finding(
            "ai_pastel_card_mosaic",
            format!(
                "figure uses {pastel_card_count} pastel-tinted boxes across {} hue family/families (Tailwind/AI-slop translucent card mosaic); replace colored pastel fills with pure-white (#FFFFFF) or neutral (#F7F8FA) surfaces, hairline strokes, and clean typographic hierarchy",
                pastel_hues.len().max(1)
            ),
        ));
    }
    if chromatic_hues.len() >= 4 {
        out.push(finding(
            "excessive_accent_palette",
            format!(
                "figure spans {} distinct chromatic hue families (rainbow AI styling); top-venue publication craft restricts diagrams to 1 primary scholarly accent + at most 1 semantic contrast + neutral ink/gray hairlines",
                chromatic_hues.len()
            ),
        ));
    }
    out
}

/// Local renderer backend kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FigureBackend {
    RsvgConvert,
    Inkscape,
    Mutool,
    ChromiumHeadlessShell,
}

impl FigureBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RsvgConvert => "rsvg-convert",
            Self::Inkscape => "inkscape",
            Self::Mutool => "mutool",
            Self::ChromiumHeadlessShell => "chrome-headless-shell",
        }
    }
}

/// Discovered renderer executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRenderer {
    pub backend: FigureBackend,
    pub path: PathBuf,
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn chromium_from_cache_roots() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(raw) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed != "0" {
            roots.push(PathBuf::from(trimmed));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".cache/ms-playwright"));
    }
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        dirs.sort();
        for dir in dirs.into_iter().rev() {
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let rels: &[&str] = if name.starts_with("chromium_headless_shell-") {
                &[
                    "chrome-headless-shell-linux64/chrome-headless-shell",
                    "chrome-linux/headless_shell",
                ]
            } else if name.starts_with("chromium-") {
                &["chrome-linux/chrome"]
            } else {
                continue;
            };
            if let Some(found) = rels
                .iter()
                .map(|rel| dir.join(rel))
                .find(|candidate| is_executable(candidate))
            {
                return Some(found);
            }
        }
    }
    None
}

fn discover_chromium() -> Option<PathBuf> {
    // Prefer the managed Playwright cache, matching tofu-browser's
    // `managed_chromium` discovery order; a bare PATH build may lack its
    // adjacent ICU data files.
    if let Some(found) = chromium_from_cache_roots() {
        return Some(found);
    }
    if let Some(found) = [
        "chrome-headless-shell",
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ]
    .iter()
    .find_map(|name| find_in_path(name))
    {
        return Some(found);
    }
    ["/usr/local/bin/chrome-headless-shell", "/opt/chrome/chrome"]
        .iter()
        .map(PathBuf::from)
        .find(|candidate| is_executable(candidate))
}

fn backend_from_executable_name(name: &str, input_is_html: bool) -> FigureBackend {
    let lower = name.to_ascii_lowercase();
    if lower.contains("rsvg") {
        FigureBackend::RsvgConvert
    } else if lower.contains("inkscape") {
        FigureBackend::Inkscape
    } else if lower.contains("mutool") {
        FigureBackend::Mutool
    } else if lower.contains("chrome")
        || lower.contains("chromium")
        || lower.contains("headless")
        || input_is_html
    {
        FigureBackend::ChromiumHeadlessShell
    } else {
        FigureBackend::Mutool
    }
}

fn explicit_renderer(
    path: &str,
    input_is_html: bool,
) -> Result<DiscoveredRenderer, FigureRenderError> {
    let candidate = PathBuf::from(path);
    if !is_executable(&candidate) {
        return Err(FigureRenderError::new(
            "converter_unavailable",
            format!("explicit renderer_path {path:?} does not exist or is not executable"),
        )
        .with_backend("explicit"));
    }
    let name = candidate
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("renderer");
    Ok(DiscoveredRenderer {
        backend: backend_from_executable_name(name, input_is_html),
        path: candidate,
    })
}

/// List renderer backends currently available on this host, for the given
/// source kind. HTML only lists Chromium-based engines.
pub fn available_renderers(input_is_html: bool) -> Vec<(FigureBackend, PathBuf)> {
    let mut found = Vec::new();
    if !input_is_html {
        for (name, backend) in [
            ("rsvg-convert", FigureBackend::RsvgConvert),
            ("inkscape", FigureBackend::Inkscape),
            ("mutool", FigureBackend::Mutool),
        ] {
            if let Some(path) = find_in_path(name) {
                found.push((backend, path));
            }
        }
    }
    if let Some(path) = discover_chromium() {
        found.push((FigureBackend::ChromiumHeadlessShell, path));
    }
    found
}

fn select_renderer(req: &FigureRenderRequest) -> Result<DiscoveredRenderer, FigureRenderError> {
    let is_html = matches!(req.input, FigureInput::Html { .. });
    if let Some(path) = req.renderer_path.as_deref() {
        return explicit_renderer(path, is_html);
    }
    if let Some((backend, path)) = available_renderers(is_html).into_iter().next() {
        return Ok(DiscoveredRenderer { backend, path });
    }
    let tried = if is_html {
        vec![
            "chrome-headless-shell".to_string(),
            "chromium".to_string(),
            "chromium-browser".to_string(),
            "google-chrome".to_string(),
            "$HOME/.cache/ms-playwright/chromium_headless_shell-*".to_string(),
        ]
    } else {
        vec![
            "rsvg-convert".to_string(),
            "inkscape".to_string(),
            "mutool".to_string(),
            "chrome-headless-shell".to_string(),
            "chromium".to_string(),
        ]
    };
    let code = if is_html {
        "unsupported_backend"
    } else {
        "converter_unavailable"
    };
    Err(FigureRenderError {
        code: code.to_string(),
        message: format!(
            "no {} -> PDF converter is installed; install one of {} or set renderer_path",
            if is_html { "HTML" } else { "SVG" },
            tried.join(", ")
        ),
        backend: None,
        tried,
        exit_status: None,
    })
}

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Result<Self, FigureRenderError> {
        let base = std::env::temp_dir();
        let digest = crc32fast::hash(tag.as_bytes());
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("tofu-figure-render-{pid}-{digest:08x}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(FigureRenderError::new(
                        "io_error",
                        format!(
                            "cannot create temporary workspace {}: {err}",
                            path.display()
                        ),
                    ))
                }
            }
        }
        Err(FigureRenderError::new(
            "io_error",
            "cannot allocate a unique temporary workspace after 64 attempts",
        ))
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), FigureRenderError> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(FigureRenderError::new(
            "invalid_request",
            format!("output path {} has no parent directory", path.display()),
        ));
    };
    fs::create_dir_all(parent).map_err(|err| {
        FigureRenderError::new(
            "io_error",
            format!("cannot create output directory {}: {err}", parent.display()),
        )
    })?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FigureRenderError::new("invalid_request", "output path has no file name"))?;
    let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(FigureRenderError::new(
            "io_error",
            format!("cannot write temporary output {}: {err}", tmp.display()),
        ));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(FigureRenderError::new(
            "io_error",
            format!("cannot publish output {}: {err}", path.display()),
        ));
    }
    Ok(())
}

struct BoundedRun {
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

fn run_bounded(command: &mut Command, timeout: Duration) -> std::io::Result<BoundedRun> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let read_all = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = pipe {
                let mut limited = pipe.take(MAX_SUBPROCESS_BYTES as u64 + 1);
                let _ = limited.read_to_end(&mut buf);
            }
            buf
        })
    };
    let stdout_task = read_all(stdout_pipe.map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let stderr_task = read_all(stderr_pipe.map(|p| Box::new(p) as Box<dyn std::io::Read + Send>));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) => {
                status = exit.code();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
            Err(err) => return Err(err),
        }
    }
    let stdout = stdout_task.join().unwrap_or_default();
    let stderr = stderr_task.join().unwrap_or_default();
    Ok(BoundedRun {
        status,
        stdout,
        stderr,
        timed_out,
    })
}

fn pdf_page_count_and_size(bytes: &[u8]) -> Option<(usize, Option<[f64; 2]>)> {
    if !bytes.starts_with(b"%PDF-") {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let page_re = regex::Regex::new(r"/Type\s*/Page\b").ok()?;
    let mut pages = page_re.find_iter(&text).count();
    if pages == 0 {
        if let Ok(count_re) = regex::Regex::new(r"/Count\s+(\d+)") {
            pages = count_re
                .captures_iter(&text)
                .filter_map(|c| c[1].parse::<usize>().ok())
                .max()
                .unwrap_or(0);
        }
    }
    if pages == 0 {
        return None;
    }
    let size = regex::Regex::new(
        r"(?s)/MediaBox\s*\[\s*([0-9.eE+-]+)\s+([0-9.eE+-]+)\s+([0-9.eE+-]+)\s+([0-9.eE+-]+)\s*\]",
    )
    .ok()
    .and_then(|re| re.captures(&text))
    .and_then(|cap| {
        let x1: f64 = cap[1].parse().ok()?;
        let y1: f64 = cap[2].parse().ok()?;
        let x2: f64 = cap[3].parse().ok()?;
        let y2: f64 = cap[4].parse().ok()?;
        let w = (x2 - x1).abs();
        let h = (y2 - y1).abs();
        (w > 0.0 && h > 0.0).then_some([w, h])
    });
    Some((pages, size))
}

fn normalize_pdf_dates(bytes: &mut [u8]) {
    const FIXED: &[u8; 14] = b"19700101000000";
    for marker in [&b"/CreationDate (D:"[..], &b"/ModDate (D:"[..]] {
        let mut from = 0usize;
        while let Some(rel) = find_subslice(&bytes[from..], marker) {
            let start = from + rel + marker.len();
            if start + FIXED.len() <= bytes.len()
                && bytes[start..start + FIXED.len()]
                    .iter()
                    .all(|b| b.is_ascii_digit())
            {
                bytes[start..start + FIXED.len()].copy_from_slice(FIXED);
            }
            from = start + FIXED.len();
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn palette_css_vars(layout: &ResolvedLayout) -> String {
    let names = ["primary", "accent", "teal", "plum", "amber", "slate"];
    let mut css = String::new();
    for (idx, (_, hex)) in layout.palette_colors.iter().enumerate().take(names.len()) {
        css.push_str(&format!("--fig-{}: #{}; ", names[idx], hex));
    }
    css.push_str("--fig-ink: #1F2933; --fig-muted: #64748B;");
    css
}

fn html_style_block(layout: &ResolvedLayout) -> String {
    let m = layout.margins;
    format!(
        "<style id=\"tofu-figure-workshop\">\n:root {{ {} }}\n@page {{ size: {:.4}mm {:.4}mm; margin: {:.4}mm {:.4}mm {:.4}mm {:.4}mm; }}\n*, *::before, *::after {{ print-color-adjust: exact; -webkit-print-color-adjust: exact; box-sizing: border-box; }}\nhtml, body {{ background: #ffffff; color: #1F2933; font-family: {}; font-size: {:.4}pt; }}\n</style>\n",
        palette_css_vars(layout),
        layout.width_mm,
        layout.height_mm,
        m.top_mm,
        m.right_mm,
        m.bottom_mm,
        m.left_mm,
        layout.font_family,
        layout.base_font_size_pt,
    )
}

fn inject_html_style(html: &str, style: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(pos) = lower.find("</head>") {
        let mut out = String::with_capacity(html.len() + style.len());
        out.push_str(&html[..pos]);
        out.push_str(style);
        out.push_str(&html[pos..]);
        return out;
    }
    if let Some(pos) = lower.find("<html") {
        let tag_end = html[pos..]
            .find('>')
            .map(|rel| pos + rel + 1)
            .unwrap_or(html.len());
        let mut out = String::with_capacity(html.len() + style.len() + 32);
        out.push_str(&html[..tag_end]);
        out.push_str("<head><meta charset=\"utf-8\">");
        out.push_str(style);
        out.push_str("</head>");
        out.push_str(&html[tag_end..]);
        return out;
    }
    let mut out = String::with_capacity(html.len() + style.len() + 96);
    out.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
    out.push_str(style);
    out.push_str("</head><body>");
    out.push_str(html);
    out.push_str("</body></html>");
    out
}

fn ensure_svg_namespace(svg: &str) -> String {
    let lower = svg.to_ascii_lowercase();
    let Some(pos) = lower.find("<svg") else {
        return svg.to_string();
    };
    let Some(tag_end) = svg[pos..].find('>').map(|rel| pos + rel) else {
        return svg.to_string();
    };
    let tag = &svg[pos..tag_end];
    if tag.to_ascii_lowercase().contains("xmlns=") {
        svg.to_string()
    } else {
        let mut out = String::with_capacity(svg.len() + 48);
        out.push_str(&svg[..tag_end]);
        out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
        out.push_str(&svg[tag_end..]);
        out
    }
}

fn extract_svg_inner(svg: &str) -> Option<(String, Option<String>)> {
    let lower = svg.to_ascii_lowercase();
    let open_start = lower.find("<svg")?;
    let tag_end = svg[open_start..].find('>').map(|rel| open_start + rel)?;
    let open_tag = &svg[open_start..=tag_end];
    let view_box = parse_svg_attr(open_tag, "viewBox");
    let close = lower.rfind("</svg>")?;
    let inner = if close > tag_end + 1 {
        svg[tag_end + 1..close].to_string()
    } else {
        String::new()
    };
    Some((inner, view_box))
}

/// Wrap an SVG document onto the requested page with margins and
/// house-style defaults. A nested `<svg>` preserves the source viewBox.
fn prepare_svg_for_page(
    content: &str,
    layout: &ResolvedLayout,
) -> Result<String, FigureRenderError> {
    let cleaned = ensure_svg_namespace(content);
    let Some((inner, view_box)) = extract_svg_inner(&cleaned) else {
        return Err(FigureRenderError::new(
            "invalid_source",
            "SVG input has no <svg ...> root element",
        ));
    };
    let m = layout.margins;
    let inner_w_mm = layout.width_mm - m.left_mm - m.right_mm;
    let inner_h_mm = layout.height_mm - m.top_mm - m.bottom_mm;
    let page_w_pt = layout.width_mm * PT_PER_MM;
    let page_h_pt = layout.height_mm * PT_PER_MM;
    let inner_w_pt = inner_w_mm * PT_PER_MM;
    let inner_h_pt = inner_h_mm * PT_PER_MM;
    let left_pt = m.left_mm * PT_PER_MM;
    let top_pt = m.top_mm * PT_PER_MM;
    let view_box_attr = view_box
        .as_deref()
        .map(|vb| format!(" viewBox=\"{}\"", vb.trim()))
        .unwrap_or_default();
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{page_w_pt:.4}pt\" height=\"{page_h_pt:.4}pt\" viewBox=\"0 0 {page_w_pt:.4} {page_h_pt:.4}\" font-family=\"{}\" font-size=\"{:.4}pt\">\n<rect x=\"0\" y=\"0\" width=\"{page_w_pt:.4}\" height=\"{page_h_pt:.4}\" fill=\"#ffffff\"/>\n<svg x=\"{left_pt:.4}\" y=\"{top_pt:.4}\" width=\"{inner_w_pt:.4}\" height=\"{inner_h_pt:.4}\"{view_box_attr}>{inner}</svg>\n</svg>\n",
        layout.font_family, layout.base_font_size_pt,
    ))
}

fn render_html_for_chromium(html: &str, layout: &ResolvedLayout) -> String {
    inject_html_style(html, &html_style_block(layout))
}

fn render_svg_html_wrapper(svg: &str, layout: &ResolvedLayout) -> String {
    let style = html_style_block(layout);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">{style}<style>html,body{{margin:0;padding:0;width:{:.4}mm;height:{:.4}mm;overflow:hidden}}svg{{display:block;width:{:.4}mm;height:{:.4}mm}}</style></head><body>{svg}</body></html>",
        layout.width_mm, layout.height_mm, layout.width_mm, layout.height_mm
    )
}

fn stderr_snippet(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    let snippet: String = trimmed.chars().take(400).collect();
    if snippet.is_empty() {
        "(no stderr)".to_string()
    } else {
        snippet
    }
}

fn chromium_command(
    renderer: &Path,
    html_path: &Path,
    temp: &Path,
    layout: &ResolvedLayout,
) -> Result<Command, FigureRenderError> {
    let profile = temp.join("profile");
    fs::create_dir_all(&profile).map_err(|err| {
        FigureRenderError::new(
            "io_error",
            format!("cannot create Chromium profile dir: {err}"),
        )
    })?;
    let out = temp.join("render.pdf");
    let mut cmd = Command::new(renderer);
    cmd.args([
        "--headless",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-sync",
        "--disable-default-apps",
        "--no-first-run",
        "--no-default-browser-check",
        "--no-proxy-server",
        "--disable-breakpad",
        "--hide-scrollbars",
        "--no-pdf-header-footer",
        "--host-resolver-rules=MAP * ~NOTFOUND",
    ]);
    cmd.arg(format!("--force-device-scale-factor={}", layout.scale));
    cmd.arg(format!("--user-data-dir={}", profile.display()));
    cmd.arg(format!("--print-to-pdf={}", out.display()));
    let url = format!("file://{}", html_path.display());
    cmd.arg(url);
    Ok(cmd)
}

fn run_renderer(
    renderer: &DiscoveredRenderer,
    prepared: &PreparedInput,
    temp: &TempWorkspace,
    layout: &ResolvedLayout,
) -> Result<Vec<u8>, FigureRenderError> {
    let backend = renderer.backend;
    let out_path = temp.path.join("render.pdf");
    let mut command = match (backend, prepared) {
        (FigureBackend::ChromiumHeadlessShell, PreparedInput::Html(html)) => {
            let html_path = temp.path.join("figure.html");
            fs::write(&html_path, html).map_err(|err| {
                FigureRenderError::new("io_error", format!("cannot write HTML temp file: {err}"))
            })?;
            chromium_command(&renderer.path, &html_path, &temp.path, layout)?
        }
        (FigureBackend::ChromiumHeadlessShell, PreparedInput::Svg(svg)) => {
            let html = render_svg_html_wrapper(svg, layout);
            let html_path = temp.path.join("figure.html");
            fs::write(&html_path, html).map_err(|err| {
                FigureRenderError::new("io_error", format!("cannot write HTML temp file: {err}"))
            })?;
            chromium_command(&renderer.path, &html_path, &temp.path, layout)?
        }
        (FigureBackend::RsvgConvert, PreparedInput::Svg(svg)) => {
            let input = temp.path.join("figure.svg");
            fs::write(&input, svg).map_err(|err| {
                FigureRenderError::new("io_error", format!("cannot write SVG temp file: {err}"))
            })?;
            let mut cmd = Command::new(&renderer.path);
            cmd.args(["--format=pdf", "--output"])
                .arg(&out_path)
                .arg(&input);
            cmd
        }
        (FigureBackend::Inkscape, PreparedInput::Svg(svg)) => {
            let input = temp.path.join("figure.svg");
            fs::write(&input, svg).map_err(|err| {
                FigureRenderError::new("io_error", format!("cannot write SVG temp file: {err}"))
            })?;
            let mut cmd = Command::new(&renderer.path);
            cmd.arg("--export-type=pdf")
                .arg(format!("--export-filename={}", out_path.display()))
                .arg(&input);
            cmd
        }
        (FigureBackend::Mutool, PreparedInput::Svg(svg)) => {
            let input = temp.path.join("figure.svg");
            fs::write(&input, svg).map_err(|err| {
                FigureRenderError::new("io_error", format!("cannot write SVG temp file: {err}"))
            })?;
            let mut cmd = Command::new(&renderer.path);
            cmd.arg("convert").arg("-o").arg(&out_path).arg(&input);
            cmd
        }
        (_, PreparedInput::Html(_)) => {
            return Err(FigureRenderError::new(
                "unsupported_backend",
                format!(
                    "backend {} cannot render HTML; install Chromium headless shell",
                    backend.as_str()
                ),
            )
            .with_backend(backend.as_str()))
        }
    };
    let run = run_bounded(&mut command, RENDER_TIMEOUT).map_err(|err| {
        let code = if err.kind() == std::io::ErrorKind::NotFound
            || err.kind() == std::io::ErrorKind::PermissionDenied
        {
            "converter_unavailable"
        } else {
            "renderer_failed"
        };
        FigureRenderError::new(
            code,
            format!(
                "cannot execute {} ({}): {err}",
                backend.as_str(),
                renderer.path.display()
            ),
        )
        .with_backend(backend.as_str())
    })?;
    if run.timed_out {
        return Err(FigureRenderError::new(
            "renderer_failed",
            format!(
                "{} timed out after {}s",
                backend.as_str(),
                RENDER_TIMEOUT.as_secs()
            ),
        )
        .with_backend(backend.as_str()));
    }
    if run.status != Some(0) {
        return Err(FigureRenderError {
            code: "renderer_failed".to_string(),
            message: format!(
                "{} exited with status {:?}: {}",
                backend.as_str(),
                run.status,
                stderr_snippet(&run.stderr)
            ),
            backend: Some(backend.as_str().to_string()),
            tried: Vec::new(),
            exit_status: run.status,
        });
    }
    match fs::read(&out_path) {
        Ok(bytes) if !bytes.is_empty() => Ok(bytes),
        Ok(_) => Err(FigureRenderError::new(
            "renderer_failed",
            format!("{} exited 0 but wrote an empty PDF", backend.as_str()),
        )
        .with_backend(backend.as_str())),
        Err(err) => Err(FigureRenderError::new(
            "renderer_failed",
            format!(
                "{} exited 0 but did not write {}: {err}",
                backend.as_str(),
                out_path.display()
            ),
        )
        .with_backend(backend.as_str())),
    }
}

enum PreparedInput {
    Html(String),
    Svg(String),
}

/// PDF page-size tolerance in points (Chromium rounds CSS millimetres to its
/// 1/96in device pixel grid; measured drift is < 0.1pt).
pub const PAGE_SIZE_TOLERANCE_PT: f64 = 1.5;

/// Pure-Rust SHA-256 (FIPS 180-4) for the receipt digest; zero new crates.
fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut data = bytes.to_vec();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let round = [a, b, c, d, e, f, g, hh];
        for (slot, value) in h.iter_mut().zip(round) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().map(|w| format!("{w:08x}")).collect()
}

/// Deterministic preflight house-style audit without invoking a renderer.
/// The returned findings use the same codes as [`render_figure`] rejections.
pub fn audit_figure_request(req: &FigureRenderRequest) -> FigureHouseStyleAudit {
    let mut findings = Vec::new();
    match resolve_layout(req) {
        Ok(layout) => {
            if layout.min_font_pt < MIN_EFFECTIVE_FONT_PT {
                findings.push(finding(
                    "tiny_font_constraint",
                    format!(
                        "min_font_pt {} is below the legible floor",
                        layout.min_font_pt
                    ),
                ));
            }
            findings.extend(audit_figure_source(
                &req.input,
                layout.min_font_pt,
                layout.base_font_size_pt,
            ));
        }
        Err(err) => findings.push(finding(&err.code, err.message)),
    }
    FigureHouseStyleAudit::from_findings(findings)
}

/// Inject a read-only Chromium DOM layout & text-collision audit probe into an
/// already-validated (script-free) HTML figure and extract real browser geometry.
fn run_chromium_dom_layout_audit(
    renderer: &Path,
    prepared_html: &str,
    temp: &TempWorkspace,
    layout: &ResolvedLayout,
) -> Option<DomLayoutAudit> {
    let vp_w = ((layout.width_mm / MM_PER_INCH) * 96.0).round().max(120.0) as u32;
    let vp_h = ((layout.height_mm / MM_PER_INCH) * 96.0).round().max(80.0) as u32;
    let probe_script = format!(
        r#"<script id="tofu-dom-audit-probe">
(function(){{
  const vw = {vp_w}, vh = {vp_h};
  const nodes = [];
  const clipped = [];
  const overflows = [];
  let minFontPx = Infinity;
  let pastelCards = 0;
  const chromaticHues = new Set();
  function parseRgb(s) {{
    if (!s || s === 'none' || s === 'transparent') return null;
    const m = s.match(/rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)/);
    if (!m) return null;
    const a = m[4] === undefined ? 1 : parseFloat(m[4]);
    if (a < 0.08) return null;
    return [parseFloat(m[1])/255, parseFloat(m[2])/255, parseFloat(m[3])/255];
  }}
  function rgbToHsl(r, g, b) {{
    const mx = Math.max(r, g, b), mn = Math.min(r, g, b), l = (mx + mn) / 2, d = mx - mn;
    if (d < 1e-6) return [0, 0, l];
    const s = l > 0.5 ? d / (2 - mx - mn) : d / (mx + mn);
    let h = mx === r ? ((g - b) / d + (g < b ? 6 : 0)) : (mx === g ? ((b - r) / d + 2) : ((r - g) / d + 4));
    return [h * 60, s, l];
  }}
  function hueBucket(h) {{
    const x = ((h % 360) + 360) % 360;
    if (x < 25 || x >= 335) return 0;
    if (x < 75) return 1;
    if (x < 175) return 2;
    if (x < 235) return 3;
    if (x < 290) return 4;
    return 5;
  }}
  const all = document.querySelectorAll('body *');
  for (const el of all) {{
    if (el.id === 'tofu-dom-audit-probe' || el.id === 'tofu-dom-audit-out') continue;
    const cs = window.getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) continue;
    const tag = el.tagName.toLowerCase();
    const inIcon = !!el.closest('svg.fs-ico');
    if (!inIcon && r.width >= 30 && r.height >= 14) {{
      const col = tag === 'rect' ? parseRgb(cs.fill) : parseRgb(cs.backgroundColor);
      if (col) {{
        const chroma = Math.max(col[0], col[1], col[2]) - Math.min(col[0], col[1], col[2]);
        const [h, s, l] = rgbToHsl(col[0], col[1], col[2]);
        if (chroma >= 0.045 && s >= 0.22 && l >= 0.18 && l <= 0.96) chromaticHues.add(hueBucket(h));
        if (chroma >= 0.045 && s >= 0.25 && l >= 0.84 && l <= 0.985) pastelCards++;
      }}
    }}
    const isSvgText = tag === 'text' || tag === 'tspan';
    const hasDirectText = Array.from(el.childNodes).some(n => n.nodeType === 3 && n.textContent.trim().length > 0);
    if (isSvgText || hasDirectText) {{
      const fs = parseFloat(cs.fontSize);
      if (isFinite(fs) && fs > 0 && fs < minFontPx) minFontPx = fs;
      nodes.push({{ el, tag, text: (el.textContent || '').trim().slice(0, 32), x0: r.left, y0: r.top, x1: r.right, y1: r.bottom }});
    }}
    if (!isSvgText && (cs.overflow === 'hidden' || cs.overflowX === 'hidden' || cs.overflowY === 'hidden')) {{
      if (el.scrollWidth > el.clientWidth + 2 || el.scrollHeight > el.clientHeight + 2) {{
        clipped.push(tag + ':' + (el.textContent || '').trim().slice(0, 28));
      }}
    }}
    if (r.right > vw + 2.5 || r.bottom > vh + 2.5 || r.left < -2.5 || r.top < -2.5) {{
      if (isSvgText || hasDirectText) {{
        overflows.push(tag + ':' + (el.textContent || '').trim().slice(0, 28));
      }}
    }}
  }}
  const overlaps = [];
  for (let i = 0; i < nodes.length; i++) {{
    for (let j = i + 1; j < nodes.length; j++) {{
      const a = nodes[i], b = nodes[j];
      if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
      const ox = Math.min(a.x1, b.x1) - Math.max(a.x0, b.x0);
      const oy = Math.min(a.y1, b.y1) - Math.max(a.y0, b.y0);
      if (ox > 1.5 && oy > 1.5 && ox * oy > 4.0) {{
        overlaps.push(a.text + ' <-> ' + b.text);
        if (overlaps.length >= 12) break;
      }}
    }}
    if (overlaps.length >= 12) break;
  }}
  // Geometric arrow-anchor accuracy audit: inspect SVG arrows (marker-end) via exact CTM tip coordinates.
  const arrowIssues = [];
  const targetBoxes = [];
  for (const el of all) {{
    const t = el.tagName.toLowerCase();
    if (el.closest('svg.fs-ico')) continue;
    if (t === 'rect' || t === 'circle' || t === 'ellipse' || t === 'polygon' || t === 'text') {{
      const r = el.getBoundingClientRect();
      if (r.width >= 3 && r.height >= 3 && r.width < vw * 0.92) {{
        targetBoxes.push({{ el, tag: t, x0: r.left, y0: r.top, x1: r.right, y1: r.bottom, text: (el.textContent || '').trim().slice(0, 24) }});
      }}
    }}
  }}
  const arrowEls = document.querySelectorAll('svg line[marker-end], svg path[marker-end], svg polyline[marker-end]');
  for (const ae of arrowEls) {{
    if (ae.closest('svg.fs-ico')) continue;
    try {{
      const len = typeof ae.getTotalLength === 'function' ? ae.getTotalLength() : 0;
      if (len < 6) continue;
      const ptEnd = ae.getPointAtLength(len);
      const ctm = ae.getScreenCTM();
      if (!ctm) continue;
      const tx = ptEnd.x * ctm.a + ptEnd.y * ctm.c + ctm.e;
      const ty = ptEnd.x * ctm.b + ptEnd.y * ctm.d + ctm.f;
      let minDist = Infinity;
      let stabbedText = null;
      let deepBox = false;
      for (const tb of targetBoxes) {{
        if (tb.el === ae) continue;
        const dx = Math.max(tb.x0 - tx, 0, tx - tb.x1);
        const dy = Math.max(tb.y0 - ty, 0, ty - tb.y1);
        const dist = Math.hypot(dx, dy);
        if (dist < minDist) minDist = dist;
        if (tb.tag === 'text' && tx > tb.x0 + 1.5 && tx < tb.x1 - 1.5 && ty > tb.y0 + 1.5 && ty < tb.y1 - 1.5) {{
          stabbedText = tb.text || 'text';
        }}
        if (tb.tag === 'rect' && tb.x1 - tb.x0 >= 28 && tb.y1 - tb.y0 >= 22) {{
          const inset = Math.min(tx - tb.x0, tb.x1 - tx, ty - tb.y0, tb.y1 - ty);
          if (inset > 11) deepBox = true;
        }}
      }}
      if (stabbedText) {{
        arrowIssues.push('dom.arrow_stab_into_text: tip lands inside "' + stabbedText + '"');
      }} else if (minDist > 16) {{
        arrowIssues.push('dom.arrow_floating_tip: tip at (' + Math.round(tx) + ',' + Math.round(ty) + ') is ' + Math.round(minDist) + 'px from nearest target');
      }} else if (deepBox && minDist === 0) {{
        // only flag deep penetration if tip is not targeting a circle/node inside that container
        const nearInner = targetBoxes.some(tb => tb.tag !== 'rect' && Math.hypot(Math.max(tb.x0 - tx, 0, tx - tb.x1), Math.max(tb.y0 - ty, 0, ty - tb.y1)) <= 8);
        if (!nearInner) {{
          arrowIssues.push('dom.arrow_deep_penetration: tip penetrates >11px inside container box instead of stopping at border');
        }}
      }}
      if (arrowIssues.length >= 10) break;
    }} catch (_e) {{}}
  }}
  const pre = document.createElement('pre');
  pre.id = 'tofu-dom-audit-out';
  pre.textContent = JSON.stringify({{
    checked: nodes.length,
    clipped: clipped.slice(0, 12),
    overlaps: overlaps,
    overflows: overflows.slice(0, 12),
    pastelCards: pastelCards,
    chromaticHues: chromaticHues.size,
    arrowIssues: arrowIssues,
    minFontPt: isFinite(minFontPx) ? Math.round((minFontPx * 72 / 96) * 100) / 100 : null
  }});
  document.body.appendChild(pre);
}})();
</script>"#
    );
    let injected = if let Some(pos) = prepared_html.to_ascii_lowercase().rfind("</body>") {
        let mut s = String::with_capacity(prepared_html.len() + probe_script.len());
        s.push_str(&prepared_html[..pos]);
        s.push_str(&probe_script);
        s.push_str(&prepared_html[pos..]);
        s
    } else {
        format!("{prepared_html}{probe_script}")
    };
    let probe_path = temp.path.join("figure_dom_audit.html");
    fs::write(&probe_path, &injected).ok()?;
    let profile = temp.path.join("profile_audit");
    fs::create_dir_all(&profile).ok()?;
    let mut cmd = Command::new(renderer);
    cmd.args([
        "--headless",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-sync",
        "--no-first-run",
        "--no-proxy-server",
        "--host-resolver-rules=MAP * ~NOTFOUND",
        "--virtual-time-budget=2000",
        "--dump-dom",
    ]);
    cmd.arg(format!("--window-size={vp_w},{vp_h}"));
    cmd.arg(format!("--user-data-dir={}", profile.display()));
    cmd.arg(format!("file://{}", probe_path.display()));
    let run = run_bounded(&mut cmd, Duration::from_secs(15)).ok()?;
    if run.timed_out || run.status != Some(0) {
        return None;
    }
    let dom = String::from_utf8_lossy(&run.stdout);
    let marker = r#"id="tofu-dom-audit-out">"#;
    let start = dom.find(marker)? + marker.len();
    let end = dom[start..].find("</pre>")? + start;
    let raw_json = dom[start..end]
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let v: serde_json::Value = serde_json::from_str(&raw_json).ok()?;
    let checked_nodes = v["checked"].as_u64().unwrap_or(0) as usize;
    let clipped: Vec<String> = v["clipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let overlaps: Vec<String> = v["overlaps"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let overflows: Vec<String> = v["overflows"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let min_font_pt = v["minFontPt"].as_f64();
    let pastel_card_count = v["pastelCards"].as_u64().unwrap_or(0) as usize;
    let chromatic_hue_families = v["chromaticHues"].as_u64().unwrap_or(0) as usize;
    let arrow_issues: Vec<String> = v["arrowIssues"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut findings = Vec::new();
    for c in &clipped {
        findings.push(format!("dom.text_clipped: {c}"));
    }
    for o in &overlaps {
        findings.push(format!("dom.text_overlap: {o}"));
    }
    for ov in &overflows {
        findings.push(format!("dom.canvas_overflow: {ov}"));
    }
    for ai in &arrow_issues {
        findings.push(ai.clone());
    }
    if pastel_card_count >= 5 {
        findings.push(format!(
            "dom.ai_pastel_card_mosaic: {pastel_card_count} rendered pastel-tinted boxes detected; use crisp #FFFFFF/#F7F8FA surfaces and thin hairlines"
        ));
    }
    if chromatic_hue_families >= 4 {
        findings.push(format!(
            "dom.excessive_accent_palette: {chromatic_hue_families} chromatic hue families rendered; restrict to 1 primary accent + at most 1 semantic contrast + neutrals"
        ));
    }
    if let Some(pt) = min_font_pt {
        if pt < layout.min_font_pt {
            findings.push(format!(
                "dom.font_below_floor: computed min font {pt:.2}pt < {:.1}pt floor",
                layout.min_font_pt
            ));
        }
    }
    let passed = findings.is_empty();
    Some(DomLayoutAudit {
        active: true,
        passed,
        viewport_px: [vp_w, vp_h],
        checked_nodes,
        clipped_count: clipped.len(),
        overlap_pair_count: overlaps.len(),
        overflow_count: overflows.len(),
        pastel_card_count,
        chromatic_hue_families,
        arrow_misaligned_count: arrow_issues.len(),
        min_font_pt,
        findings,
    })
}

/// Extract a structured, print-point `FigureVectorScene` (native editable shapes,
/// connectors with arrowheads, text runs, and crisp vector SVG math/icon assets)
/// from an already-validated HTML/SVG figure using Headless Chromium layout geometry.
fn run_chromium_vector_scene_extract(
    renderer: &Path,
    prepared_html: &str,
    temp: &TempWorkspace,
    layout: &ResolvedLayout,
) -> Option<FigureVectorScene> {
    let vp_w = ((layout.width_mm / MM_PER_INCH) * 96.0).round().max(120.0) as u32;
    let vp_h = ((layout.height_mm / MM_PER_INCH) * 96.0).round().max(80.0) as u32;
    let width_pt = round2(layout.width_mm * PT_PER_MM);
    let height_pt = round2(layout.height_mm * PT_PER_MM);
    let extract_script = format!(
        r#"<script id="tofu-scene-extract-probe">
(function(){{
  const pxToPt = 72.0 / 96.0;
  const r2 = v => Math.round(v * 100) / 100;
  function parseColor(s) {{
    if (!s || s === 'none' || s === 'transparent') return null;
    const m = s.match(/rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)/);
    if (!m) return null;
    const a = m[4] === undefined ? 1 : parseFloat(m[4]);
    if (a < 0.02) return null;
    const h = n => Math.max(0, Math.min(255, Math.round(parseFloat(n)))).toString(16).padStart(2, '0').toUpperCase();
    return {{ hex: '#' + h(m[1]) + h(m[2]) + h(m[3]), alpha: r2(a) }};
  }}
  function strokeStyleFrom(dash, borderStyle) {{
    if (borderStyle === 'dotted') return 'dotted';
    if (borderStyle === 'dashed') return 'dashed';
    if (dash && dash !== 'none' && dash !== '0px') {{
      const first = parseFloat(dash.split(/[,\s]+/)[0] || '0');
      return first > 0 && first <= 2.5 ? 'dotted' : 'dashed';
    }}
    return 'solid';
  }}
  const elements = [];
  let seq = 1;
  const skippedSubtrees = new Set();
  const isSkipped = el => {{
    let cur = el;
    while (cur) {{
      if (skippedSubtrees.has(cur)) return true;
      cur = cur.parentElement;
    }}
    return false;
  }};
  const all = document.querySelectorAll('body *');
  for (const el of all) {{
    if (el.id === 'tofu-scene-extract-probe' || el.id === 'tofu-scene-extract-out') continue;
    if (isSkipped(el)) continue;
    const cs = window.getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) continue;
    const r = el.getBoundingClientRect();
    const tag = el.tagName.toLowerCase();
    if (el.closest('defs, marker, clipPath, mask')) continue;
    const isLineLike = (tag === 'line' || tag === 'polyline' || tag === 'path');
    if (isLineLike ? (r.width < 0.5 && r.height < 0.5) : (r.width < 0.5 || r.height < 0.5)) continue;
    const xPt = r2(r.left * pxToPt), yPt = r2(r.top * pxToPt);
    const wPt = r2(r.width * pxToPt), hPt = r2(r.height * pxToPt);

    // 1. Capture inline Computer Modern math SVGs (`fm-math`), flat icons (`fs-ico`), or small emblem SVGs atomically,
    // while ALWAYS decomposing connector/arrow SVGs (`<line>`, `<polyline>`, `[marker-end]`, `[marker-start]`) into native PPTX connectors!
    const cls = typeof el.className === 'string' ? el.className : (el.className && el.className.baseVal) || '';
    const hasConnector = !!el.querySelector('line, polyline, [marker-end], [marker-start]');
    const isAtomicSvg = tag === 'svg' && (
      cls.includes('fm-math') || cls.includes('fs-ico') || cls.includes('tofu-math') ||
      (r.width <= 48 && r.height <= 48 && !hasConnector && !el.querySelector('text'))
    );
    if (isAtomicSvg) {{
      skippedSubtrees.add(el);
      const clone = el.cloneNode(true);
      if (!clone.getAttribute('xmlns')) clone.setAttribute('xmlns', 'http://www.w3.org/2000/svg');
      const curCol = parseColor(cs.color);
      let markup = clone.outerHTML;
      if (curCol) markup = markup.replace(/currentColor/g, curCol.hex);
      elements.push({{
        kind: 'svg_asset',
        id: 'svg_' + (seq++),
        bounds_pt: [xPt, yPt, Math.max(wPt, 1), Math.max(hPt, 1)],
        svg_markup: markup
      }});
      continue;
    }}

    // 2. SVG geometric primitives inside larger diagram SVGs
    if (el.namespaceURI === 'http://www.w3.org/2000/svg') {{
      if (tag === 'rect' || tag === 'circle' || tag === 'ellipse') {{
        const fill = parseColor(cs.fill);
        const stroke = parseColor(cs.stroke);
        const sw = parseFloat(cs.strokeWidth) || 0;
        if (!fill && (!stroke || sw <= 0.05)) continue;
        // Skip full-canvas white backdrop rect
        if (tag === 'rect' && xPt <= 0.5 && yPt <= 0.5 && wPt >= {width_pt} - 1 && hPt >= {height_pt} - 1 && fill && fill.hex === '#FFFFFF' && (!stroke || sw <= 0.05)) continue;
        const rx = tag === 'rect' ? (parseFloat(el.getAttribute('rx') || el.getAttribute('ry') || '0') * pxToPt) : 0;
        const shapeName = (tag === 'circle' || tag === 'ellipse') ? 'ellipse' : (rx > 0.5 ? 'roundRect' : 'rect');
        elements.push({{
          kind: 'shape',
          id: 'shp_' + (seq++),
          shape_name: shapeName,
          bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
          corner_radius_pt: rx > 0.5 ? r2(rx) : null,
          fill_hex: fill ? fill.hex : null,
          fill_alpha: fill ? fill.alpha : 1.0,
          stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
          stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
          stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
          svg_path: null
        }});
        continue;
      }}
      if (tag === 'polygon') {{
        const fill = parseColor(cs.fill);
        const stroke = parseColor(cs.stroke);
        const sw = parseFloat(cs.strokeWidth) || 0;
        if (!fill && (!stroke || sw <= 0.05)) continue;
        const ctm = el.getScreenCTM();
        const ptsAttr = (el.getAttribute('points') || '').trim().split(/[\s,]+/).map(Number).filter(Number.isFinite);
        if (ctm && ptsAttr.length >= 6) {{
          const cmds = [];
          for (let i = 0; i + 1 < ptsAttr.length; i += 2) {{
            const gx = (ptsAttr[i] * ctm.a + ptsAttr[i+1] * ctm.c + ctm.e) * pxToPt - xPt;
            const gy = (ptsAttr[i] * ctm.b + ptsAttr[i+1] * ctm.d + ctm.f) * pxToPt - yPt;
            cmds.push((i === 0 ? 'M' : 'L') + r2(gx) + ',' + r2(gy));
          }}
          cmds.push('Z');
          elements.push({{
            kind: 'shape',
            id: 'poly_' + (seq++),
            shape_name: 'custom',
            bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
            corner_radius_pt: null,
            fill_hex: fill ? fill.hex : null,
            fill_alpha: fill ? fill.alpha : 1.0,
            stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
            stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
            stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
            svg_path: cmds.join(' ')
          }});
        }}
        continue;
      }}
      if (tag === 'line' || tag === 'polyline' || tag === 'path') {{
        const stroke = parseColor(cs.stroke);
        const fill = parseColor(cs.fill);
        const sw = parseFloat(cs.strokeWidth) || 0;
        const ctm = el.getScreenCTM();
        if (!ctm) continue;
        const hasMarkerEnd = !!(el.getAttribute('marker-end') || (cs.markerEnd && cs.markerEnd !== 'none'));
        const hasMarkerStart = !!(el.getAttribute('marker-start') || (cs.markerStart && cs.markerStart !== 'none'));
        // Sample stroke connectors/curves into exact page-coordinate polylines
        if (stroke && sw > 0.05 && (!fill || hasMarkerEnd || hasMarkerStart || tag === 'line' || tag === 'polyline')) {{
          const pts = [];
          if (tag === 'line') {{
            const x1 = parseFloat(el.getAttribute('x1') || '0'), y1 = parseFloat(el.getAttribute('y1') || '0');
            const x2 = parseFloat(el.getAttribute('x2') || '0'), y2 = parseFloat(el.getAttribute('y2') || '0');
            pts.push([r2((x1 * ctm.a + y1 * ctm.c + ctm.e) * pxToPt), r2((x1 * ctm.b + y1 * ctm.d + ctm.f) * pxToPt)]);
            pts.push([r2((x2 * ctm.a + y2 * ctm.c + ctm.e) * pxToPt), r2((x2 * ctm.b + y2 * ctm.d + ctm.f) * pxToPt)]);
          }} else if (typeof el.getTotalLength === 'function') {{
            const len = el.getTotalLength();
            if (len >= 1) {{
              const steps = Math.max(2, Math.min(20, Math.ceil(len / 14)));
              for (let i = 0; i <= steps; i++) {{
                const p = el.getPointAtLength((len * i) / steps);
                pts.push([r2((p.x * ctm.a + p.y * ctm.c + ctm.e) * pxToPt), r2((p.x * ctm.b + p.y * ctm.d + ctm.f) * pxToPt)]);
              }}
            }}
          }}
          if (pts.length >= 2) {{
            elements.push({{
              kind: 'connector',
              id: 'conn_' + (seq++),
              points_pt: pts,
              stroke_hex: stroke.hex,
              stroke_width_pt: r2(Math.max(0.4, sw * pxToPt)),
              stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
              arrow_start: hasMarkerStart ? 'triangle' : 'none',
              arrow_end: hasMarkerEnd ? 'triangle' : 'none'
            }});
          }}
        }} else if (fill && typeof el.getTotalLength === 'function') {{
          const len = el.getTotalLength();
          if (len >= 2) {{
            const steps = Math.max(4, Math.min(24, Math.ceil(len / 10)));
            const cmds = [];
            for (let i = 0; i <= steps; i++) {{
              const p = el.getPointAtLength((len * i) / steps);
              const gx = (p.x * ctm.a + p.y * ctm.c + ctm.e) * pxToPt - xPt;
              const gy = (p.x * ctm.b + p.y * ctm.d + ctm.f) * pxToPt - yPt;
              cmds.push((i === 0 ? 'M' : 'L') + r2(gx) + ',' + r2(gy));
            }}
            cmds.push('Z');
            elements.push({{
              kind: 'shape',
              id: 'path_' + (seq++),
              shape_name: 'custom',
              bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
              corner_radius_pt: null,
              fill_hex: fill.hex,
              fill_alpha: fill.alpha,
              stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
              stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
              stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
              svg_path: cmds.join(' ')
            }});
          }}
        }}
        continue;
      }}
      if (tag === 'text') {{
        const txt = (el.textContent || '').replace(/\s+/g, ' ').trim();
        if (!txt) continue;
        const col = parseColor(cs.fill) || {{ hex: '#1E293B' }};
        const fsPt = r2((parseFloat(cs.fontSize) || 10) * pxToPt);
        const fw = parseInt(cs.fontWeight, 10) || 400;
        const anchor = cs.textAnchor || 'start';
        const align = anchor === 'middle' ? 'center' : (anchor === 'end' ? 'right' : 'left');
        elements.push({{
          kind: 'text',
          id: 'txt_' + (seq++),
          bounds_pt: [r2(xPt - 1), r2(yPt - 0.5), r2(wPt + 3), r2(hPt + 1.5)],
          text: txt,
          font_family: (cs.fontFamily || 'Inter').split(',')[0].replace(/['"]/g, '').trim() || 'Inter',
          font_size_pt: Math.max(fsPt, 4.5),
          bold: fw >= 600 || cs.fontWeight === 'bold',
          italic: cs.fontStyle === 'italic',
          color_hex: col.hex,
          align: align
        }});
        continue;
      }}
      continue;
    }}

    // 3. HTML styled containers (cards, macro-stage zones, badges, dividers)
    const bg = parseColor(cs.backgroundColor);
    const bw = Math.max(
      parseFloat(cs.borderTopWidth) || 0,
      parseFloat(cs.borderRightWidth) || 0,
      parseFloat(cs.borderBottomWidth) || 0,
      parseFloat(cs.borderLeftWidth) || 0
    );
    const bStyle = cs.borderTopStyle !== 'none' ? cs.borderTopStyle
      : (cs.borderLeftStyle !== 'none' ? cs.borderLeftStyle : cs.borderBottomStyle);
    const bCol = bw > 0.1 && bStyle !== 'none'
      ? (parseColor(cs.borderTopColor) || parseColor(cs.borderLeftColor) || parseColor(cs.borderBottomColor))
      : null;
    const isFullCanvasWhite = xPt <= 0.5 && yPt <= 0.5 && wPt >= {width_pt} - 1 && hPt >= {height_pt} - 1 && bg && bg.hex === '#FFFFFF' && !bCol;
    if ((bg || bCol) && !isFullCanvasWhite) {{
      const brPx = parseFloat(cs.borderTopLeftRadius) || 0;
      const brPt = r2(brPx * pxToPt);
      const isPillCircle = brPx >= Math.min(r.width, r.height) * 0.48 && Math.abs(r.width - r.height) <= 2.0;
      const shapeName = isPillCircle ? 'ellipse' : (brPt > 0.5 ? 'roundRect' : 'rect');
      elements.push({{
        kind: 'shape',
        id: 'box_' + (seq++),
        shape_name: shapeName,
        bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
        corner_radius_pt: brPt > 0.5 ? brPt : null,
        fill_hex: bg ? bg.hex : null,
        fill_alpha: bg ? bg.alpha : 1.0,
        stroke_hex: bCol ? bCol.hex : null,
        stroke_width_pt: bCol ? r2(bw * pxToPt) : 0.0,
        stroke_style: strokeStyleFrom('', bStyle || 'solid'),
        svg_path: null
      }});
    }}

    // 4. Direct HTML text leaf nodes measured tightly via Range
    for (const child of el.childNodes) {{
      if (child.nodeType !== 3) continue;
      const txt = (child.textContent || '').replace(/\s+/g, ' ').trim();
      if (!txt) continue;
      const range = document.createRange();
      range.selectNodeContents(child);
      const tr = range.getBoundingClientRect();
      if (tr.width < 0.5 || tr.height < 0.5) continue;
      const col = parseColor(cs.color) || {{ hex: '#1E293B' }};
      const fsPt = r2((parseFloat(cs.fontSize) || 10) * pxToPt);
      const fw = parseInt(cs.fontWeight, 10) || 400;
      const ta = cs.textAlign || 'left';
      const align = ta === 'center' ? 'center' : (ta === 'right' || ta === 'end' ? 'right' : 'left');
      elements.push({{
        kind: 'text',
        id: 'txt_' + (seq++),
        bounds_pt: [
          r2(tr.left * pxToPt - 0.5),
          r2(tr.top * pxToPt - 0.5),
          r2(tr.width * pxToPt + 2.5),
          r2(tr.height * pxToPt + 1.5)
        ],
        text: txt,
        font_family: (cs.fontFamily || 'Inter').split(',')[0].replace(/['"]/g, '').trim() || 'Inter',
        font_size_pt: Math.max(fsPt, 4.5),
        bold: fw >= 600 || cs.fontWeight === 'bold',
        italic: cs.fontStyle === 'italic',
        color_hex: col.hex,
        align: align
      }});
    }}
  }}
  const pre = document.createElement('pre');
  pre.id = 'tofu-scene-extract-out';
  pre.textContent = JSON.stringify({{
    width_pt: {width_pt},
    height_pt: {height_pt},
    background_hex: '#FFFFFF',
    elements: elements
  }});
  document.body.appendChild(pre);
}})();
</script>"#
    );
    let injected = if let Some(pos) = prepared_html.to_ascii_lowercase().rfind("</body>") {
        let mut s = String::with_capacity(prepared_html.len() + extract_script.len());
        s.push_str(&prepared_html[..pos]);
        s.push_str(&extract_script);
        s.push_str(&prepared_html[pos..]);
        s
    } else {
        format!("{prepared_html}{extract_script}")
    };
    let probe_path = temp.path.join("figure_scene_extract.html");
    fs::write(&probe_path, &injected).ok()?;
    let profile = temp.path.join("profile_scene");
    fs::create_dir_all(&profile).ok()?;
    let mut cmd = Command::new(renderer);
    cmd.args([
        "--headless",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-sync",
        "--no-first-run",
        "--no-proxy-server",
        "--host-resolver-rules=MAP * ~NOTFOUND",
        "--virtual-time-budget=2000",
        "--dump-dom",
    ]);
    cmd.arg(format!("--window-size={vp_w},{vp_h}"));
    cmd.arg(format!("--user-data-dir={}", profile.display()));
    cmd.arg(format!("file://{}", probe_path.display()));
    let run = run_bounded(&mut cmd, Duration::from_secs(15)).ok()?;
    if run.timed_out || run.status != Some(0) {
        return None;
    }
    let dom = String::from_utf8_lossy(&run.stdout);
    let marker = r#"id="tofu-scene-extract-out">"#;
    let start = dom.find(marker)? + marker.len();
    let end = dom[start..].find("</pre>")? + start;
    let raw_json = dom[start..end]
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    serde_json::from_str::<FigureVectorScene>(&raw_json).ok()
}

/// Extract a laid-out `FigureVectorScene` (shapes, connectors, editable text runs,
/// and inline vector SVG assets) from an HTML or SVG figure request via Chromium headless shell.
pub fn extract_figure_vector_scene(
    req: &FigureRenderRequest,
) -> Result<FigureVectorScene, FigureRenderError> {
    let layout = resolve_layout(req)?;
    let source_findings =
        audit_figure_source(&req.input, layout.min_font_pt, layout.base_font_size_pt);
    if let Some(first) = source_findings.first() {
        return Err(FigureRenderError::new(&first.code, first.detail.clone()));
    }
    let chromium = req
        .renderer_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| is_executable(p))
        .or_else(discover_chromium)
        .ok_or_else(|| {
            FigureRenderError::new(
                "unsupported_backend",
                "vector scene extraction for editable PPTX export requires Chromium headless shell",
            )
        })?;
    let temp = TempWorkspace::new("scene-extract")?;
    let prepared_html = match &req.input {
        FigureInput::Html { content } => render_html_for_chromium(content, &layout),
        FigureInput::Svg { content } => {
            let wrapped = prepare_svg_for_page(content, &layout)?;
            render_svg_html_wrapper(&wrapped, &layout)
        }
    };
    run_chromium_vector_scene_extract(&chromium, &prepared_html, &temp, &layout).ok_or_else(|| {
        FigureRenderError::new(
            "renderer_failed",
            "Chromium headless shell did not return a valid FigureVectorScene JSON payload",
        )
    })
}

/// Render an HTML or SVG figure to a vector PDF and return the receipt.
///
/// The destination is written only after the converter succeeds and the PDF
/// passes magic-header, single-page and page-size validation.
pub fn render_figure(req: &FigureRenderRequest) -> Result<FigureRenderReceipt, FigureRenderError> {
    let layout = resolve_layout(req)?;
    let source_findings =
        audit_figure_source(&req.input, layout.min_font_pt, layout.base_font_size_pt);
    if let Some(first) = source_findings.first() {
        return Err(FigureRenderError::new(&first.code, first.detail.clone()));
    }
    let renderer = select_renderer(req)?;
    let input_is_html = matches!(req.input, FigureInput::Html { .. });
    if input_is_html && renderer.backend != FigureBackend::ChromiumHeadlessShell {
        return Err(FigureRenderError::new(
            "unsupported_backend",
            format!(
                "HTML rendering requires Chromium headless shell; selected backend {} cannot render HTML",
                renderer.backend.as_str()
            ),
        )
        .with_backend(renderer.backend.as_str()));
    }
    let temp = TempWorkspace::new(&req.output_path)?;
    let prepared = match &req.input {
        FigureInput::Html { content } => {
            PreparedInput::Html(render_html_for_chromium(content, &layout))
        }
        FigureInput::Svg { content } => PreparedInput::Svg(prepare_svg_for_page(content, &layout)?),
    };
    let mut bytes = run_renderer(&renderer, &prepared, &temp, &layout)?;
    let dom_layout_audit = match (&renderer.backend, &prepared) {
        (FigureBackend::ChromiumHeadlessShell, PreparedInput::Html(html)) => {
            run_chromium_dom_layout_audit(&renderer.path, html, &temp, &layout)
        }
        _ => None,
    };
    if !bytes.starts_with(b"%PDF-") {
        return Err(FigureRenderError::new(
            "invalid_output",
            format!(
                "{} produced {} bytes without a %PDF- header",
                renderer.backend.as_str(),
                bytes.len()
            ),
        )
        .with_backend(renderer.backend.as_str()));
    }
    let Some((page_count, parsed_size)) = pdf_page_count_and_size(&bytes) else {
        return Err(FigureRenderError::new(
            "invalid_output",
            "rendered PDF has no parseable page object or page count",
        )
        .with_backend(renderer.backend.as_str()));
    };
    if page_count != 1 {
        return Err(FigureRenderError::new(
            "unexpected_page_count",
            format!(
                "figure PDF must be a single page; renderer produced {page_count} pages (content overflow?)"
            ),
        )
        .with_backend(renderer.backend.as_str()));
    }
    let Some([width_pt, height_pt]) = parsed_size else {
        return Err(FigureRenderError::new(
            "invalid_output",
            "rendered PDF has no parseable MediaBox page size",
        )
        .with_backend(renderer.backend.as_str()));
    };
    let expected_w = layout.width_mm * PT_PER_MM;
    let expected_h = layout.height_mm * PT_PER_MM;
    if (width_pt - expected_w).abs() > PAGE_SIZE_TOLERANCE_PT
        || (height_pt - expected_h).abs() > PAGE_SIZE_TOLERANCE_PT
    {
        return Err(FigureRenderError::new(
            "page_size_mismatch",
            format!(
                "rendered page is {width_pt:.2}x{height_pt:.2}pt, expected {expected_w:.2}x{expected_h:.2}pt from {:.2}x{:.2}mm",
                layout.width_mm, layout.height_mm
            ),
        )
        .with_backend(renderer.backend.as_str()));
    }
    normalize_pdf_dates(&mut bytes);
    let pdf_sha256 = sha256_hex(&bytes);
    let output_path = PathBuf::from(&req.output_path);
    atomic_write(&output_path, &bytes)?;
    let audit = FigureHouseStyleAudit::from_findings(source_findings);
    Ok(FigureRenderReceipt {
        ok: true,
        pdf_path: req.output_path.clone(),
        source_kind: req.input.kind().to_string(),
        backend: renderer.backend.as_str().to_string(),
        renderer: renderer.path.display().to_string(),
        bytes: bytes.len() as u64,
        page_count,
        page_size_pt: [round2(width_pt), round2(height_pt)],
        page_size_mm: [round2(width_pt / PT_PER_MM), round2(height_pt / PT_PER_MM)],
        margins_mm: layout.margins,
        palette: layout.palette.clone(),
        font_family: layout.font_family.clone(),
        base_font_size_pt: layout.base_font_size_pt,
        min_font_pt: layout.min_font_pt,
        scale: layout.scale,
        pdf_sha256,
        house_style_audit: audit,
        dom_layout_audit,
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod aesthetic_restraint_tests {
    use super::*;

    #[test]
    fn rejects_tailwind_pastel_card_mosaic_and_rainbow_palette() {
        let ai_slop_svg = r##"<svg viewBox="0 0 300 200" xmlns="http://www.w3.org/2000/svg">
          <rect x="4" y="4" width="80" height="40" fill="#FEF2F2" stroke="#DC2626"/>
          <rect x="90" y="4" width="80" height="40" fill="#F0FDFA" stroke="#0F766E"/>
          <rect x="180" y="4" width="80" height="40" fill="#EFF6FF" stroke="#1D4ED8"/>
          <rect x="4" y="60" width="80" height="40" fill="#FFFBEB" stroke="#D97706"/>
          <rect x="90" y="60" width="80" height="40" fill="#E0E7FF" stroke="#4F46E5"/>
          <text x="10" y="20" font-size="10">Demo</text>
        </svg>"##;
        let findings = audit_figure_aesthetic_restraint(ai_slop_svg);
        assert!(
            findings.iter().any(|f| f.code == "ai_pastel_card_mosaic"),
            "expected ai_pastel_card_mosaic: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.code == "excessive_accent_palette"),
            "expected excessive_accent_palette: {findings:?}"
        );
    }

    #[test]
    fn accepts_restrained_white_and_two_accent_editorial_figure() {
        let editorial_svg = r##"<svg viewBox="0 0 300 200" xmlns="http://www.w3.org/2000/svg">
          <rect x="4" y="4" width="80" height="40" fill="#FFFFFF" stroke="#181C24"/>
          <rect x="90" y="4" width="80" height="40" fill="#F7F8FA" stroke="#CBD5E1"/>
          <rect x="180" y="4" width="80" height="40" fill="#FFFFFF" stroke="#1D4E6E"/>
          <rect x="4" y="60" width="80" height="40" fill="#FFFFFF" stroke="#A83E30"/>
          <text x="10" y="20" font-size="10">Clean</text>
        </svg>"##;
        let findings = audit_figure_aesthetic_restraint(editorial_svg);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn accepts_qiguang_chen_low_chroma_morandi_macro_stage_zones_with_white_modules() {
        let morandi_html = r##"<!doctype html><html><head><style>
          .stage-a { background: #F1F5F9; border: 1px dashed #CBD5E1; border-radius: 6px; }
          .stage-b { background: #EEF5F2; border: 1px dashed #CBD5E1; border-radius: 6px; }
          .stage-c { background: #F8F5F0; border: 1px dashed #CBD5E1; border-radius: 6px; }
          .stage-d { background: #F4F2F8; border: 1px dashed #CBD5E1; border-radius: 6px; }
          .node { background: #FFFFFF; border: 1px solid #1D4E6E; }
          .warn { background: #FFFFFF; border: 1px solid #A83E30; }
        </style></head><body><div class="stage-a"><div class="node">Encoder</div></div></body></html>"##;
        let findings = audit_figure_aesthetic_restraint(morandi_html);
        assert!(
            findings.is_empty(),
            "Morandi low-chroma stage zones must not be flagged as Tailwind pastel slop: {findings:?}"
        );
    }
}
