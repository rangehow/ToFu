//! Publication-grade pure-vector LaTeX/TikZ/pgfplots figure, multi-branch architecture
//! diagram, composite teaser, algorithm pseudocode, takeaway box, and `booktabs` table
//! engine for CCF-A main-conference papers.
//!
//! Empirically grounded in:
//! - 127 high-citation CCF-A LaTeX source trees (`docs/CCFA_CORPUS_ANALYSIS.md`):
//!   92.1% vector PDF/TikZ figures, 96.1% `booktabs`, 48.8% uncertainty bands/±,
//!   44.9% `\cmidrule` grouped headers, 30.7% bold-best/underline-second ranking.
//! - 30 real 2023–2026 CCF-A Best Paper / Outstanding / Oral manuscripts (ACL 2025 Best NSA,
//!   NeurIPS 2025 Best Gated Attention, ICLR 2026 Outstanding, ICML 2025 Outstanding,
//!   CVPR 2025 Best VGGT, ICLR 2025 Outstanding AlphaEdit/ShallowSafety/LearningDynamics,
//!   NeurIPS 2024 Best VAR/TestTimeActiveFT, FlashAttention-3, Mamba-2, SimPO, SGLang, vLLM):
//!   median 8 body figures (60% multi-panel), 3 tables, 12 equations, 34-word self-contained
//!   captions, side-by-side qualitative cases (14.8%), multi-branch architecture diagrams
//!   (14.3%), scaling curves (15.7%), breakdown bars, Pareto frontiers, radar profiles, and
//!   clean `adjustbox` table/figure sizing without font distortion or row-tint overhang.
//!
//! Zero Python / matplotlib dependency; compiles natively with `pdflatex`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// Escape prose/label text strictly for LaTeX outside math mode (escapes `$` as `\$`).
pub fn tex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str(r"\textbackslash{}"),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '%' => out.push_str(r"\%"),
            '_' => out.push_str(r"\_"),
            '&' => out.push_str(r"\&"),
            '#' => out.push_str(r"\#"),
            '$' => out.push_str(r"\$"),
            '^' => out.push_str(r"\textasciicircum{}"),
            '~' => out.push_str(r"\textasciitilde{}"),
            '×' => out.push_str(r"$\times$"),
            '±' => out.push_str(r"$\pm$"),
            '≤' => out.push_str(r"$\le$"),
            '≥' => out.push_str(r"$\ge$"),
            '≈' => out.push_str(r"$\approx$"),
            '→' => out.push_str(r"$\to$"),
            '←' => out.push_str(r"$\leftarrow$"),
            '↑' => out.push_str(r"$\uparrow$"),
            '↓' => out.push_str(r"$\downarrow$"),
            '−' => out.push_str(r"$-$"),
            '\u{2014}' => out.push_str("---"),
            '\u{2013}' => out.push_str("--"),
            '\u{201c}' => out.push_str("``"),
            '\u{201d}' => out.push_str("''"),
            '\u{2018}' => out.push('`'),
            '\u{2019}' => out.push('\''),
            c => out.push(c),
        }
    }
    out
}

/// Math-aware LaTeX escaper for figure labels, diagram nodes, axis labels, table headers,
/// algorithm comments, and callouts.
///
/// Preserves balanced inline math spans (`$...$`) verbatim (e.g. `$\mathcal{O}(d)$`,
/// `$B = 512$`, `$\mathbf{K}_e^\top \mathbf{V}_e$`, `$2.9\times$`) while strictly escaping
/// prose special characters (`%`, `_`, `&`, `#`, `{`, `}`, `^`, `~`, `\`) and converting
/// Unicode scientific symbols (`×`, `±`, `≤`, `≥`, `→`, Greek letters) outside math mode.
/// An unclosed lone `$` (e.g. `"$100"`) is safely escaped as `\$`.
pub fn tex_escape_math_aware(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len() + 16);
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        // Already-escaped LaTeX punctuation (`\$`, `\%`, `\&`, `\_`, `\#`, `\{`, `\}`) in source:
        // preserve verbatim instead of double-escaping `\` into `\textbackslash{}\%`!
        if ch == '\\'
            && i + 1 < n
            && matches!(chars[i + 1], '$' | '%' | '&' | '_' | '#' | '{' | '}')
        {
            out.push('\\');
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Preserve non-breaking tie `~` immediately preceding a LaTeX reference/citation
        // (e.g. `Theorem~\ref{thm:bound}`, `Eq.~\eqref{eq:fold}`) instead of `\textasciitilde{}`.
        if ch == '~' && i + 1 < n && chars[i + 1] == '\\' {
            let rest: String = chars[i + 2..(i + 12).min(n)].iter().collect();
            if rest.starts_with("ref{")
                || rest.starts_with("eqref{")
                || rest.starts_with("autoref{")
                || rest.starts_with("cref{")
                || rest.starts_with("Cref{")
                || rest.starts_with("cite")
            {
                out.push('~');
                i += 1;
                continue;
            }
        }
        // Preserve safe inline LaTeX cross-references and formatting macros (`\ref{...}`,
        // `\eqref{...}`, `\citep{...}`, `\citet{...}`, `\cite{...}`, `\textsc{...}`, `\emph{...}`,
        // `\textbf{...}`, `\textit{...}`) inside takeaway boxes, case studies, and captions.
        if ch == '\\' && i + 1 < n && chars[i + 1].is_ascii_alphabetic() {
            let mut k = i + 1;
            while k < n && chars[k].is_ascii_alphabetic() {
                k += 1;
            }
            let cmd: String = chars[i + 1..k].iter().collect();
            let is_ident_cmd = matches!(
                cmd.as_str(),
                "ref" | "eqref" | "autoref" | "cref" | "Cref" | "cite" | "citep" | "citet"
            );
            let is_style_cmd = matches!(cmd.as_str(), "textsc" | "emph" | "textbf" | "textit");
            if (is_ident_cmd || is_style_cmd) && k < n && chars[k] == '{' {
                let mut depth = 0usize;
                let mut m = k;
                let mut close = None;
                while m < n {
                    if chars[m] == '\n' {
                        break;
                    }
                    if chars[m] == '\\' && m + 1 < n {
                        m += 2;
                        continue;
                    }
                    if chars[m] == '{' {
                        depth += 1;
                    } else if chars[m] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(m);
                            break;
                        }
                    }
                    m += 1;
                }
                if let Some(end_brace) = close {
                    let inner: String = chars[k + 1..end_brace].iter().collect();
                    if is_ident_cmd {
                        out.push('\\');
                        out.push_str(&cmd);
                        out.push('{');
                        out.push_str(&inner);
                        out.push('}');
                    } else {
                        out.push('\\');
                        out.push_str(&cmd);
                        out.push('{');
                        out.push_str(&tex_escape_math_aware(&inner));
                        out.push('}');
                    }
                    i = end_brace + 1;
                    continue;
                }
            }
        }
        // Raw LaTeX line break `\\` inside a single-line label would trigger
        // `! LaTeX Error: There's no line here to end.` inside unaligned TikZ nodes;
        // collapse to a clean space.
        if ch == '\\' && i + 1 < n && chars[i + 1] == '\\' {
            out.push(' ');
            i += 2;
            continue;
        }
        // Potential inline math span `$ ... $`
        if ch == '$' {
            // Find matching unescaped closing `$` on the same line.
            let mut j = i + 1;
            let mut found = None;
            while j < n {
                if chars[j] == '\n' {
                    break;
                }
                if chars[j] == '\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if chars[j] == '$' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                let inner: String = chars[i + 1..end].iter().collect();
                let trimmed = inner.trim();
                // Reject empty `$$` or currency-like `$10 and $20` spans containing spaces
                // around plain words with no math tokens.
                let looks_currency = trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
                    && trimmed.contains(" and ");
                if !trimmed.is_empty() && !looks_currency {
                    out.push('$');
                    // Inside math mode, still guard bare `%` so comments cannot break the line.
                    for mc in inner.chars() {
                        if mc == '%' {
                            out.push_str(r"\%");
                        } else {
                            out.push(mc);
                        }
                    }
                    out.push('$');
                    i = end + 1;
                    continue;
                }
            }
            out.push_str(r"\$");
            i += 1;
            continue;
        }

        // Prose outside math mode.
        match ch {
            '\\' => out.push_str(r"\textbackslash{}"),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '%' => out.push_str(r"\%"),
            '_' => out.push_str(r"\_"),
            '&' => out.push_str(r"\&"),
            '#' => out.push_str(r"\#"),
            '^' => out.push_str(r"\textasciicircum{}"),
            '~' => out.push_str(r"\textasciitilde{}"),
            '×' => out.push_str(r"$\times$"),
            '±' => out.push_str(r"$\pm$"),
            '≤' => out.push_str(r"$\le$"),
            '≥' => out.push_str(r"$\ge$"),
            '≈' => out.push_str(r"$\approx$"),
            '≠' => out.push_str(r"$\neq$"),
            '→' => out.push_str(r"$\to$"),
            '←' => out.push_str(r"$\leftarrow$"),
            '↑' => out.push_str(r"$\uparrow$"),
            '↓' => out.push_str(r"$\downarrow$"),
            '−' => out.push_str(r"$-$"),
            'α' => out.push_str(r"$\alpha$"),
            'β' => out.push_str(r"$\beta$"),
            'γ' => out.push_str(r"$\gamma$"),
            'δ' => out.push_str(r"$\delta$"),
            'ε' | 'ϵ' => out.push_str(r"$\epsilon$"),
            'λ' => out.push_str(r"$\lambda$"),
            'μ' => out.push_str(r"$\mu$"),
            'σ' => out.push_str(r"$\sigma$"),
            'τ' => out.push_str(r"$\tau$"),
            'θ' => out.push_str(r"$\theta$"),
            'π' => out.push_str(r"$\pi$"),
            'Δ' => out.push_str(r"$\Delta$"),
            'Σ' => out.push_str(r"$\Sigma$"),
            'Ω' => out.push_str(r"$\Omega$"),
            '⊕' => out.push_str(r"$\oplus$"),
            '⊗' => out.push_str(r"$\otimes$"),
            '⊙' => out.push_str(r"$\odot$"),
            '\u{2014}' => out.push_str("---"),
            '\u{2013}' => out.push_str("--"),
            '\u{201c}' => out.push_str("``"),
            '\u{201d}' => out.push_str("''"),
            '\u{2018}' => out.push('`'),
            '\u{2019}' => out.push('\''),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// Format a finite floating-point number cleanly (no trailing `.000000`).
pub fn fmt_num(v: f64, decimals: usize) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let s = format!("{v:.decimals$}");
    if decimals == 0 {
        return s;
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Curated, colorblind-safe CCF-A visual palette preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PalettePreset {
    /// Muted editorial academic cobalt + terracotta + emerald + plum + ochre + slate
    /// (distilled from ViT, SAM, DINOv2, NSA, Gated Attention, and top NeurIPS/ICLR/CVPR aesthetics).
    #[default]
    Editorial,
    /// Strict Okabe-Ito colorblind-safe scientific palette.
    OkabeIto,
}

impl PalettePreset {
    pub fn from_name(name: Option<&str>) -> Self {
        match name.map(|s| s.trim().to_lowercase()).as_deref() {
            Some("okabe_ito" | "okabe-ito" | "colorblind") => Self::OkabeIto,
            _ => Self::Editorial,
        }
    }

    /// Series color names & HTML hex codes (index 0 is reserved for `Ours` / primary).
    pub fn series_colors(self) -> [(&'static str, &'static str); 6] {
        match self {
            Self::Editorial => [
                ("tofuPrimary", "1F5A96"), // deep academic cobalt
                ("tofuAccent", "C85A32"),  // warm terracotta
                ("tofuTeal", "1E8466"),    // editorial emerald
                ("tofuPlum", "7D4E8D"),    // muted plum
                ("tofuAmber", "C98A1C"),   // warm ochre
                ("tofuSlate", "636E7A"),   // cool neutral slate
            ],
            Self::OkabeIto => [
                ("tofuPrimary", "0072B2"),
                ("tofuAccent", "D55E00"),
                ("tofuTeal", "009E73"),
                ("tofuPlum", "CC79A7"),
                ("tofuAmber", "E69F00"),
                ("tofuSlate", "56B4E9"),
            ],
        }
    }

    /// Primary RGB tuple `(r, g, b)` in `[0, 255]` for WCAG contrast calculation.
    fn primary_rgb(self) -> (f64, f64, f64) {
        match self {
            Self::Editorial => (31.0, 90.0, 150.0),
            Self::OkabeIto => (0.0, 114.0, 178.0),
        }
    }

    /// Emit `\definecolor` block suitable for any document preamble or standalone figure.
    pub fn preamble_colors(self) -> String {
        let mut lines = Vec::new();
        for (name, hex) in self.series_colors() {
            lines.push(format!("\\definecolor{{{name}}}{{HTML}}{{{hex}}}"));
        }
        for (name, hex) in [
            ("tofuTintBlue", "EBF2FA"),
            ("tofuTintCoral", "FCF0EB"),
            ("tofuTintTeal", "EBF6F2"),
            ("tofuTintAmber", "FDF6E7"),
            ("tofuTintPlum", "F4EEF7"),
            ("tofuTintGray", "F4F5F7"),
            ("tofuBorder", "CBD3DC"),
            ("tofuInk", "1F2933"),
            ("tofuMuted", "64748B"),
            ("tofuGain", "217346"),
            ("tofuLoss", "B83B3B"),
            ("tofuCiteBlue", "0071BC"),
            ("tofuGold", "D49B1A"),
        ] {
            lines.push(format!("\\definecolor{{{name}}}{{HTML}}{{{hex}}}"));
        }
        lines.join("\n")
    }
}

/// Compute WCAG 2.1 relative luminance for an RGB color in `[0, 255]`.
fn relative_luminance(r: f64, g: f64, b: f64) -> f64 {
    let lin = |c: f64| {
        let s = (c / 255.0).clamp(0.0, 1.0);
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// Choose `"white"` or `"tofuInk"` for optimal WCAG contrast on a blended
/// `tofuPrimary!pct!tofuTintGray` heatmap cell.
fn heatmap_text_color(palette: PalettePreset, pct: f64) -> &'static str {
    let (pr, pg, pb) = palette.primary_rgb();
    let (gr, gg, gb) = (244.0, 245.0, 247.0); // tofuTintGray #F4F5F7
    let t = (pct / 100.0).clamp(0.0, 1.0);
    let bg_l = relative_luminance(
        pr * t + gr * (1.0 - t),
        pg * t + gg * (1.0 - t),
        pb * t + gb * (1.0 - t),
    );
    let ink_l = relative_luminance(31.0, 41.0, 51.0); // tofuInk #1F2933
    let contrast_white = (1.0 + 0.05) / (bg_l + 0.05);
    let contrast_ink = (bg_l + 0.05) / (ink_l + 0.05);
    if contrast_white >= contrast_ink {
        "white"
    } else {
        "tofuInk"
    }
}

/// Required LaTeX preamble additions to render all ToFu vector figures & tables cleanly.
pub fn figure_preamble_packages(palette: PalettePreset) -> String {
    format!(
        "\\usepackage{{booktabs}}\n\
         \\usepackage{{multirow}}\n\
         \\usepackage{{colortbl}}\n\
         \\usepackage{{adjustbox}}\n\
         \\usepackage{{xcolor}}\n\
         \\usepackage{{tikz}}\n\
         \\usetikzlibrary{{arrows.meta,positioning,fit,backgrounds,shapes.geometric,calc,patterns,decorations.pathreplacing}}\n\
         \\usepackage{{pgfplots}}\n\
         \\usepgfplotslibrary{{groupplots,fillbetween}}\n\
         \\pgfplotsset{{compat=1.18}}\n\
         {}\n",
        palette.preamble_colors()
    )
}

/// Wrap any `tikzpicture`, `composite`, table, or callout body in a self-contained
/// `\documentclass[border=5pt]{standalone}` file so it compiles independently into a
/// tight cropped vector PDF (and PNG preview).
pub fn wrap_standalone_tex(tikz_body: &str, palette: PalettePreset) -> String {
    let trimmed = tikz_body.trim();
    let needs_minipage = trimmed.contains("\\linewidth") || trimmed.contains("\\begin{minipage}");
    let body = if needs_minipage {
        format!("\\begin{{minipage}}{{15.8cm}}\n{trimmed}\n\\end{{minipage}}")
    } else {
        trimmed.to_string()
    };
    format!(
        "\\documentclass[border=5pt]{{standalone}}\n\
         \\usepackage[T1]{{fontenc}}\n\
         \\usepackage[utf8]{{inputenc}}\n\
         \\usepackage{{amsmath,amssymb}}\n\
         \\usepackage{{helvet}}\n\
         {}\
         \\begin{{document}}\n\
         {body}\n\
         \\end{{document}}\n",
        figure_preamble_packages(palette),
    )
}

/// Wrap a standalone figure `.tex` path in a clean publication float with automatic
/// shrink-only `adjustbox{max width=\linewidth}` so wide diagrams/charts NEVER overflow
/// single-column or two-column margins and NEVER scale up small charts.
pub fn wrap_figure_float(rel_path: &str, caption: &str, label: &str, wide: bool) -> String {
    let env = if wide { "figure*" } else { "figure" };
    format!(
        "\\begin{{{env}}}[t]\n\
         \\centering\n\
         \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
         \\input{{{rel_path}}}\n\
         \\end{{adjustbox}}\n\
         \\caption{{{}}}\n\
         \\label{{{}}}\n\
         \\end{{{env}}}\n",
        caption.trim(),
        label.trim()
    )
}

// ── Weak-Model-Forgiving Serde Helpers ───────────────────────────────────

/// Accept `["Label", 85.4]`, `[85.4, "Label"]`, `{"label":"Label","y":85.4}`,
/// `{"name":"Label","value":85.4}`, `{"label":"64K","x":64.0}`, or `null`.
fn de_opt_named_num<'de, D>(deserializer: D) -> Result<Option<(String, f64)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    let Some(v) = opt else {
        return Ok(None);
    };
    match v {
        Value::Array(arr) if arr.len() >= 2 => {
            if let (Some(s), Some(n)) = (arr[0].as_str(), arr[1].as_f64()) {
                Ok(Some((s.to_string(), n)))
            } else if let (Some(n), Some(s)) = (arr[0].as_f64(), arr[1].as_str()) {
                Ok(Some((s.to_string(), n)))
            } else {
                Err(serde::de::Error::custom(
                    "expected [label, number] or {label, y/x/value}",
                ))
            }
        }
        Value::Object(map) => {
            let label = map
                .get("label")
                .or_else(|| map.get("name"))
                .or_else(|| map.get("title"))
                .or_else(|| map.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("Reference")
                .to_string();
            let num = map
                .get("y")
                .or_else(|| map.get("x"))
                .or_else(|| map.get("value"))
                .or_else(|| map.get("val"))
                .and_then(Value::as_f64)
                .ok_or_else(|| {
                    serde::de::Error::custom(
                        "reference_line/vertical_marker object needs numeric y/x/value",
                    )
                })?;
            Ok(Some((label, num)))
        }
        Value::Number(n) => {
            let f = n
                .as_f64()
                .ok_or_else(|| serde::de::Error::custom("invalid number"))?;
            Ok(Some(("Reference".to_string(), f)))
        }
        _ => Err(serde::de::Error::custom(
            "expected [label, number] or {label, y/x/value}",
        )),
    }
}

/// Accept either a single string or a list of strings (e.g. `inputs: "K, V"` or `["K", "V"]`).
fn de_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    let Some(v) = opt else {
        return Ok(Vec::new());
    };
    match v {
        Value::String(s) => Ok(if s.trim().is_empty() {
            Vec::new()
        } else {
            vec![s]
        }),
        Value::Array(arr) => Ok(arr
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()),
        _ => Ok(Vec::new()),
    }
}

// ── 1. Multi-Series Line & Scaling Curve Chart ───────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct LinePoint {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub err: Option<f64>,
}

impl<'de> Deserialize<'de> for LinePoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::Array(arr) if arr.len() >= 2 => {
                let x = arr[0]
                    .as_f64()
                    .ok_or_else(|| serde::de::Error::custom("LinePoint[0] must be number x"))?;
                let y = arr[1]
                    .as_f64()
                    .ok_or_else(|| serde::de::Error::custom("LinePoint[1] must be number y"))?;
                let err = arr.get(2).and_then(Value::as_f64);
                Ok(Self { x, y, err })
            }
            Value::Object(map) => {
                let x = map
                    .get("x")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| serde::de::Error::custom("LinePoint missing numeric `x`"))?;
                let y = map
                    .get("y")
                    .or_else(|| map.get("value"))
                    .and_then(Value::as_f64)
                    .ok_or_else(|| serde::de::Error::custom("LinePoint missing numeric `y`"))?;
                let err = map
                    .get("err")
                    .or_else(|| map.get("std"))
                    .or_else(|| map.get("se"))
                    .or_else(|| map.get("error"))
                    .and_then(Value::as_f64);
                Ok(Self { x, y, err })
            }
            _ => Err(serde::de::Error::custom(
                "LinePoint expects {x, y, err?} or [x, y, err?]",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineSeries {
    #[serde(alias = "label", alias = "method")]
    pub name: String,
    #[serde(alias = "data", alias = "values")]
    pub points: Vec<LinePoint>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub dashed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineAnnotation {
    pub x: f64,
    pub y: f64,
    #[serde(alias = "label")]
    pub text: String,
    #[serde(default)]
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineChartSpec {
    #[serde(alias = "x_label")]
    pub xlabel: String,
    #[serde(alias = "y_label")]
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub log_x: bool,
    #[serde(default, deserialize_with = "de_opt_named_num")]
    pub reference_line: Option<(String, f64)>,
    #[serde(default, deserialize_with = "de_opt_named_num")]
    pub vertical_marker: Option<(String, f64)>,
    #[serde(default)]
    pub annotations: Vec<LineAnnotation>,
    pub series: Vec<LineSeries>,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub height_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

const SERIES_MARKS: [&str; 6] = ["*", "square*", "triangle*", "diamond*", "pentagon*", "o"];

/// Render a publication-grade multi-series pgfplots line/scaling chart with optional
/// translucent confidence bands (`fill between`), horizontal baseline ceiling, vertical
/// regime divider, direct callout annotations, and top-centered borderless horizontal legend.
pub fn render_line_chart_tex(spec: &LineChartSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(4.5);

    let mut ordered: Vec<(usize, &LineSeries)> = spec.series.iter().enumerate().collect();
    ordered.sort_by_key(|(idx, s)| (!s.is_ours, *idx));

    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;
    for (_, s) in &ordered {
        for p in &s.points {
            if p.x.is_finite() && p.y.is_finite() {
                x_min = x_min.min(p.x);
                x_max = x_max.max(p.x);
                let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                y_min = y_min.min(p.y - e);
                y_max = y_max.max(p.y + e);
            }
        }
    }

    let mut axis_opts = vec![
        "scale only axis".to_string(),
        format!("width={width:.2}cm"),
        format!("height={height:.2}cm"),
        "axis x line*=bottom".to_string(),
        "axis y line*=left".to_string(),
        "axis line style={tofuInk!85, line width=0.7pt}".to_string(),
        "tick align=outside".to_string(),
        "tick style={tofuInk!75, line width=0.6pt}".to_string(),
        "tick label style={font=\\footnotesize, color=tofuInk}".to_string(),
        "label style={font=\\small, color=tofuInk}".to_string(),
        "title style={font=\\small\\bfseries, color=tofuInk, yshift=2pt}".to_string(),
        "grid=major".to_string(),
        "grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string(),
        format!("xlabel={{{}}}", tex_escape_math_aware(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape_math_aware(&spec.ylabel)),
        "enlarge x limits=0.05".to_string(),
        "enlarge y limits=0.12".to_string(),
    ];
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
    }
    if spec.log_x {
        axis_opts.push("xmode=log".to_string());
    }
    let show_legend = ordered.len() > 1 || spec.reference_line.is_some();
    if show_legend {
        let total_entries = ordered.len() + usize::from(spec.reference_line.is_some());
        let cols = if width <= 7.8 {
            if total_entries <= 3 {
                total_entries
            } else {
                2
            }
        } else {
            total_entries.min(4)
        };
        axis_opts.push(format!(
            "legend style={{draw=none, fill=none, at={{(0.5,{})}}, anchor=south, legend columns={cols}, font=\\scriptsize, /tikz/every even column/.append style={{column sep=6pt}}}}",
            if spec.title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                "1.16"
            } else {
                "1.04"
            }
        ));
        axis_opts.push("legend cell align=left".to_string());
    }

    let mut plots = Vec::new();
    for (rank, (_, s)) in ordered.iter().enumerate() {
        let color = colors[rank % colors.len()].0;
        let mark = SERIES_MARKS[rank % SERIES_MARKS.len()];
        let lw = if s.is_ours { "1.85pt" } else { "1.15pt" };
        let ms = if s.is_ours { "2.3pt" } else { "1.8pt" };
        let style_extra = if s.dashed {
            ", densely dashed"
        } else if !s.is_ours && rank >= 3 {
            ", densely dotted"
        } else {
            ""
        };
        let has_err = s
            .points
            .iter()
            .any(|p| p.err.is_some_and(|e| e.is_finite() && e > 0.0));
        if has_err {
            let hi_pts: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| {
                    let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                    format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y + e, 4))
                })
                .collect();
            let lo_pts: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| {
                    let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                    format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y - e, 4))
                })
                .collect();
            plots.push(format!(
                "\\addplot[name path=hi{rank}, draw=none, forget plot] coordinates {{{}}};\n\
                 \\addplot[name path=lo{rank}, draw=none, forget plot] coordinates {{{}}};\n\
                 \\addplot[fill={color}, fill opacity=0.14, forget plot] fill between[of=hi{rank} and lo{rank}];",
                hi_pts.join(" "),
                lo_pts.join(" ")
            ));
        }
        let coords: Vec<String> = s
            .points
            .iter()
            .filter(|p| p.x.is_finite() && p.y.is_finite())
            .map(|p| format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y, 4)))
            .collect();
        if coords.is_empty() {
            continue;
        }
        let label = if s.is_ours {
            format!("\\textbf{{{}}}", tex_escape_math_aware(&s.name))
        } else {
            tex_escape_math_aware(&s.name)
        };
        plots.push(format!(
            "\\addplot[color={color}, line width={lw}{style_extra}, mark={mark}, mark size={ms}, mark options={{solid, fill={color}}}] coordinates {{{}}};\n\
             {}",
            coords.join(" "),
            if show_legend {
                format!("\\addlegendentry{{{label}}}")
            } else {
                String::new()
            }
        ));
    }

    if let Some((ref_label, ref_y)) = &spec.reference_line {
        if x_min.is_finite() && x_max.is_finite() && ref_y.is_finite() {
            plots.push(format!(
                "\\addplot[color=tofuMuted, dashed, line width=1.1pt, no markers] coordinates {{({},{}) ({},{})}};\n\
                 \\addlegendentry{{{}}}",
                fmt_num(x_min, 4),
                fmt_num(*ref_y, 4),
                fmt_num(x_max, 4),
                fmt_num(*ref_y, 4),
                tex_escape_math_aware(ref_label)
            ));
        }
    }

    if let Some((v_label, vx)) = &spec.vertical_marker {
        if vx.is_finite() && y_min.is_finite() && y_max.is_finite() {
            plots.push(format!(
                "\\draw[tofuAccent!80, densely dotted, line width=0.95pt] ({{axis cs:{},0}} |- {{rel axis cs:0,0}}) -- ({{axis cs:{},0}} |- {{rel axis cs:0,1}}) node[pos=0.96, left, font=\\scriptsize\\bfseries, color=tofuAccent, fill=white, fill opacity=0.85, text opacity=1, inner sep=1.2pt, rounded corners=1pt] {{{}}};",
                fmt_num(*vx, 4),
                fmt_num(*vx, 4),
                tex_escape_math_aware(v_label)
            ));
        }
    }

    if !spec.annotations.is_empty() || spec.vertical_marker.is_some() {
        axis_opts.push("clip=false".to_string());
    }
    for ann in &spec.annotations {
        if ann.x.is_finite() && ann.y.is_finite() && !ann.text.trim().is_empty() {
            let x_frac = if spec.log_x && x_min > 0.0 && x_max > x_min && ann.x > 0.0 {
                (ann.x.ln() - x_min.ln()) / (x_max.ln() - x_min.ln())
            } else if x_max > x_min {
                (ann.x - x_min) / (x_max - x_min)
            } else {
                0.5
            };
            let base_anc = ann.anchor.as_deref().unwrap_or("south").trim();
            let resolved_anc = match base_anc {
                "north" if x_frac > 0.75 => "north east",
                "south" if x_frac > 0.75 => "south east",
                "north" if x_frac < 0.25 => "north west",
                "south" if x_frac < 0.25 => "south west",
                other => other,
            };
            let shift = match resolved_anc {
                "north" => "yshift=-6.5pt",
                "north east" => "xshift=-3pt, yshift=-6.5pt",
                "north west" => "xshift=3pt, yshift=-6.5pt",
                "south" => "yshift=6.5pt",
                "south east" => "xshift=-3pt, yshift=6.5pt",
                "south west" => "xshift=3pt, yshift=6.5pt",
                "east" => "xshift=-6.5pt",
                "west" => "xshift=6.5pt",
                _ => "yshift=6pt",
            };
            plots.push(format!(
                "\\node[anchor={resolved_anc}, {shift}, font=\\scriptsize\\bfseries, color=tofuPrimary, fill=tofuTintBlue, draw=tofuPrimary!45, rounded corners=2pt, inner sep=1.8pt] at (axis cs:{},{}) {{{}}};",
                fmt_num(ann.x, 4),
                fmt_num(ann.y, 4),
                tex_escape_math_aware(&ann.text)
            ));
        }
    }

    format!(
        "\\begin{{tikzpicture}}\n\
         \\begin{{axis}}[\n  {}\n]\n\
         {}\n\
         \\end{{axis}}\n\
         \\end{{tikzpicture}}",
        axis_opts.join(",\n  "),
        plots.join("\n")
    )
}

// ── 2. Grouped / Ablation Bar Chart with Error Bars ──────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct BarDatum {
    pub y: f64,
    #[serde(default)]
    pub err: Option<f64>,
}

impl<'de> Deserialize<'de> for BarDatum {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::Number(n) => {
                let y = n
                    .as_f64()
                    .ok_or_else(|| serde::de::Error::custom("invalid bar value"))?;
                Ok(Self { y, err: None })
            }
            Value::Array(arr) if !arr.is_empty() => {
                let y = arr[0]
                    .as_f64()
                    .ok_or_else(|| serde::de::Error::custom("BarDatum[0] must be number"))?;
                let err = arr.get(1).and_then(Value::as_f64);
                Ok(Self { y, err })
            }
            Value::Object(map) => {
                let y = map
                    .get("y")
                    .or_else(|| map.get("value"))
                    .or_else(|| map.get("val"))
                    .or_else(|| map.get("mean"))
                    .or_else(|| map.get("v"))
                    .and_then(Value::as_f64)
                    .ok_or_else(|| serde::de::Error::custom("BarDatum missing numeric `y`"))?;
                let err = map
                    .get("err")
                    .or_else(|| map.get("std"))
                    .or_else(|| map.get("se"))
                    .or_else(|| map.get("error"))
                    .and_then(Value::as_f64);
                Ok(Self { y, err })
            }
            _ => Err(serde::de::Error::custom(
                "BarDatum expects number or {y, err?}",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarSeries {
    #[serde(alias = "label")]
    pub name: String,
    #[serde(alias = "data", alias = "bars")]
    pub values: Vec<BarDatum>,
    #[serde(default)]
    pub is_ours: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarChartSpec {
    #[serde(alias = "labels", alias = "x", alias = "methods")]
    pub categories: Vec<String>,
    #[serde(alias = "y_label")]
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub ymin: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_named_num")]
    pub reference_line: Option<(String, f64)>,
    pub series: Vec<BarSeries>,
    #[serde(default)]
    pub show_values: bool,
    #[serde(default)]
    pub horizontal: bool,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub height_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a publication-grade grouped or ablation bar chart (vertical or horizontal)
/// with error-bar-aware value label clearance, non-colliding reference line, clean top
/// legend, and visual distinction for `Ours`.
pub fn render_bar_chart_tex(spec: &BarChartSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let n_cats = spec.categories.len().max(1);
    let n_series = spec.series.len().max(1);
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(if spec.horizontal {
        4.2_f64.max(n_cats as f64 * 0.92)
    } else {
        4.6
    });

    // Compute data range + max error bar height so value labels clear error-bar caps cleanly.
    let mut data_min = spec.ymin.unwrap_or(f64::INFINITY);
    let mut data_max = f64::NEG_INFINITY;
    let mut max_err = 0.0_f64;
    for s in &spec.series {
        for d in &s.values {
            if d.y.is_finite() {
                let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                data_min = data_min.min(d.y - e);
                data_max = data_max.max(d.y + e);
                max_err = max_err.max(e);
            }
        }
    }
    if let Some((_, ref_y)) = &spec.reference_line {
        if ref_y.is_finite() {
            data_max = data_max.max(*ref_y);
        }
    }
    let span = (data_max - data_min.min(0.0)).max(1e-6);
    // Error-bar height in points along the value axis (1 cm = 28.3465 pt).
    let axis_cm = if spec.horizontal { width } else { height };
    let err_pt = (max_err / span) * (axis_cm * 28.3465);
    let label_shift_pt = if max_err > 0.0 {
        (err_pt + 4.0).clamp(6.5, 16.0)
    } else {
        3.0
    };

    let bar_w_pt = if n_series == 1 {
        (140.0 / (n_cats as f64)).clamp(10.0, 20.0)
    } else {
        (125.0 / ((n_cats * n_series) as f64)).clamp(7.0, 12.5)
    };

    let sym_coords: Vec<String> = spec
        .categories
        .iter()
        .map(|c| tex_escape_math_aware(c))
        .collect();
    let mut axis_opts = Vec::new();

    if spec.horizontal {
        axis_opts.push(format!("xbar={}pt", if n_series > 1 { "2" } else { "0" }));
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push(format!(
            "enlarge y limits={:.2}",
            if n_cats <= 3 { 0.30 } else { 0.18 }
        ));
        axis_opts.push(format!(
            "enlarge x limits={{upper, value={}}}",
            if spec.show_values { "0.24" } else { "0.14" }
        ));
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("xmajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major y tick style=transparent".to_string());
        axis_opts.push("x tick label style={font=\\footnotesize, color=tofuInk}".to_string());
        axis_opts.push("y tick label style={font=\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "xlabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("ytick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("yticklabels={{{}}}", tick_lbls.join(",")));
        axis_opts.push("y dir=reverse".to_string());
        if let Some(ymin) = spec.ymin {
            axis_opts.push(format!("xmin={}", fmt_num(ymin, 3)));
        }
        if spec.show_values {
            axis_opts.push("nodes near coords".to_string());
            axis_opts.push("nodes near coords align={horizontal}".to_string());
            axis_opts.push(format!(
                "every node near coord/.append style={{font=\\scriptsize, color=tofuInk, xshift={label_shift_pt:.1}pt, fill=white, fill opacity=0.84, text opacity=1, inner sep=0.8pt, rounded corners=1pt}}"
            ));
        }
    } else {
        let rotate = if spec.categories.iter().any(|c| c.len() > 11) {
            ", rotate=16, anchor=east"
        } else {
            ""
        };
        let upper_pad = if spec.show_values && spec.reference_line.is_some() {
            "0.30"
        } else if spec.show_values {
            "0.24"
        } else {
            "0.14"
        };
        axis_opts.push(format!("ybar={}pt", if n_series > 1 { "2" } else { "0" }));
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push(format!(
            "enlarge x limits={:.2}",
            if n_cats <= 3 { 0.28 } else { 0.16 }
        ));
        axis_opts.push(format!("enlarge y limits={{upper, value={upper_pad}}}"));
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("ymajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major x tick style=transparent".to_string());
        axis_opts.push(format!(
            "x tick label style={{font=\\footnotesize, color=tofuInk{rotate}}}"
        ));
        axis_opts.push("y tick label style={font=\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "ylabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("xtick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("xticklabels={{{}}}", tick_lbls.join(",")));
        if let Some(ymin) = spec.ymin {
            axis_opts.push(format!("ymin={}", fmt_num(ymin, 3)));
        } else {
            // Protect lower error bars from clipping the x-axis spine when ymin is omitted!
            let mut low = f64::INFINITY;
            let mut high = f64::NEG_INFINITY;
            for s in &spec.series {
                for d in &s.values {
                    if d.y.is_finite() {
                        let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                        low = low.min(d.y - e);
                        high = high.max(d.y + e);
                    }
                }
            }
            if low.is_finite() && high.is_finite() && low > 0.0 {
                let pad = ((high - low).max(4.0) * 0.16).max(2.0);
                let auto_ymin = (low - pad).max(0.0).floor();
                axis_opts.push(format!("ymin={}", fmt_num(auto_ymin, 1)));
            }
        }
        if spec.show_values {
            axis_opts.push("nodes near coords".to_string());
            axis_opts.push("nodes near coords align={vertical}".to_string());
            axis_opts.push(format!(
                "every node near coord/.append style={{font=\\scriptsize, color=tofuInk, yshift={label_shift_pt:.1}pt, fill=white, fill opacity=0.86, text opacity=1, inner sep=0.8pt, rounded corners=1pt}}"
            ));
        }
    }

    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts
            .push("title style={font=\\small\\bfseries, color=tofuInk, yshift=4pt}".to_string());
    }

    let show_legend = spec.series.len() > 1;
    if show_legend {
        let cols = spec.series.len().min(4);
        axis_opts.push(format!(
            "legend style={{draw=none, fill=none, at={{(0.5,{})}}, anchor=south, legend columns={cols}, font=\\footnotesize, /tikz/every even column/.append style={{column sep=7pt}}}}",
            if spec.title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                "1.14"
            } else {
                "1.04"
            }
        ));
        axis_opts.push("legend image code/.code={\\draw[#1, rounded corners=1pt] (0cm,-0.08cm) rectangle (0.28cm,0.12cm);}".to_string());
    }

    let mut plots = Vec::new();
    let mut non_ours_idx = 1usize;
    for s in &spec.series {
        let (color, fill_pct, border_lw) = if s.is_ours {
            (colors[0].0, 88, "0.85pt")
        } else {
            let c = colors[non_ours_idx % colors.len()].0;
            non_ours_idx += 1;
            (c, 58, "0.65pt")
        };
        let has_err = s
            .values
            .iter()
            .any(|d| d.err.is_some_and(|e| e.is_finite() && e > 0.0));
        let coords: Vec<String> = s
            .values
            .iter()
            .take(n_cats)
            .enumerate()
            .filter(|(_, d)| d.y.is_finite())
            .map(|(cidx, d)| {
                let yv = fmt_num(d.y, 3);
                let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                if spec.horizontal {
                    if has_err {
                        format!("({yv},{cidx}) +- ({},0)", fmt_num(e, 3))
                    } else {
                        format!("({yv},{cidx})")
                    }
                } else if has_err {
                    format!("({cidx},{yv}) +- (0,{})", fmt_num(e, 3))
                } else {
                    format!("({cidx},{yv})")
                }
            })
            .collect();
        let err_opts = if has_err {
            if spec.horizontal {
                ", error bars/.cd, x dir=both, x explicit, error bar style={line width=0.7pt, color=tofuInk!85}"
            } else {
                ", error bars/.cd, y dir=both, y explicit, error bar style={line width=0.7pt, color=tofuInk!85}"
            }
        } else {
            ""
        };
        let mut block = format!(
            "\\addplot[fill={color}!{fill_pct}, draw={color}, line width={border_lw}, rounded corners=1.2pt{err_opts}] coordinates {{\n  {}\n}};",
            coords.join(" ")
        );
        if show_legend {
            let lbl = if s.is_ours {
                format!("\\textbf{{{}}}", tex_escape_math_aware(&s.name))
            } else {
                tex_escape_math_aware(&s.name)
            };
            block.push_str(&format!("\n\\addlegendentry{{{lbl}}}"));
        }
        plots.push(block);
    }

    if let Some((ref_lbl, ref_y)) = &spec.reference_line {
        let last_idx = n_cats.saturating_sub(1);
        if spec.horizontal {
            plots.push(format!(
                "\\draw[tofuMuted, dashed, line width=1.0pt] ({{axis cs:{},0}} |- {{rel axis cs:0,0}}) -- ({{axis cs:{},{last_idx}}} |- {{rel axis cs:0,1}}) node[pos=0.04, below right, font=\\scriptsize\\bfseries, color=tofuMuted, fill=white, fill opacity=0.88, text opacity=1, inner sep=1.2pt, rounded corners=1pt] {{{}}};",
                fmt_num(*ref_y, 3),
                fmt_num(*ref_y, 3),
                tex_escape_math_aware(ref_lbl)
            ));
        } else {
            // Draw reference line behind bars with label badge cleanly on the right margin.
            plots.insert(
                0,
                format!(
                    "\\draw[tofuMuted, dashed, line width=0.95pt] ({{rel axis cs:0,0}} |- {{axis cs:0,{}}}) -- ({{rel axis cs:1,0}} |- {{axis cs:{last_idx},{}}}) node[pos=0.99, above left, yshift=1pt, font=\\scriptsize\\bfseries, color=tofuMuted, fill=white, fill opacity=0.88, text opacity=1, inner sep=1.2pt, rounded corners=1pt] {{{}}};",
                    fmt_num(*ref_y, 3),
                    fmt_num(*ref_y, 3),
                    tex_escape_math_aware(ref_lbl)
                ),
            );
        }
    }

    format!(
        "\\begin{{tikzpicture}}\n\
         \\begin{{axis}}[\n  {}\n]\n\
         {}\n\
         \\end{{axis}}\n\
         \\end{{tikzpicture}}",
        axis_opts.join(",\n  "),
        plots.join("\n")
    )
}

// ── 2b. Stacked Breakdown Bar Chart (Latency / Memory / Cost Profiling) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackedComponent {
    pub name: String,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackedBarSpec {
    pub categories: Vec<String>,
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    pub components: Vec<StackedComponent>,
    #[serde(default)]
    pub show_totals: bool,
    #[serde(default)]
    pub horizontal: bool,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub height_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a publication-grade stacked breakdown bar chart (e.g. latency / memory /
/// compute profiling across methods) with muted palette, clean top legend, and optional
/// total callouts.
pub fn render_stacked_bar_tex(spec: &StackedBarSpec) -> String {
    if spec.categories.is_empty() || spec.components.is_empty() {
        return String::new();
    }
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let n_cats = spec.categories.len();
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(if spec.horizontal {
        3.8_f64.max(n_cats as f64 * 0.85)
    } else {
        4.5
    });
    let bar_w_pt = (130.0 / (n_cats as f64)).clamp(11.0, 20.0);
    let sym_coords: Vec<String> = spec
        .categories
        .iter()
        .map(|c| tex_escape_math_aware(c))
        .collect();

    let mut axis_opts = Vec::new();
    if spec.horizontal {
        axis_opts.push("xbar stacked".to_string());
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push("xmin=0".to_string());
        axis_opts.push(format!(
            "enlarge y limits={:.2}",
            if n_cats <= 3 { 0.30 } else { 0.18 }
        ));
        axis_opts.push("enlarge x limits={upper, value=0.20}".to_string());
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("xmajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major y tick style=transparent".to_string());
        axis_opts.push("tick label style={font=\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "xlabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("ytick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("yticklabels={{{}}}", tick_lbls.join(",")));
        axis_opts.push("y dir=reverse".to_string());
    } else {
        let rotate = if spec.categories.iter().any(|c| c.len() > 11) {
            ", rotate=16, anchor=east"
        } else {
            ""
        };
        axis_opts.push("ybar stacked".to_string());
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push("ymin=0".to_string());
        axis_opts.push(format!(
            "enlarge x limits={:.2}",
            if n_cats <= 3 { 0.28 } else { 0.18 }
        ));
        axis_opts.push("enlarge y limits={upper, value=0.20}".to_string());
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("ymajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major x tick style=transparent".to_string());
        axis_opts.push(format!(
            "x tick label style={{font=\\footnotesize, color=tofuInk{rotate}}}"
        ));
        axis_opts.push("y tick label style={font=\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "ylabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("xtick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("xticklabels={{{}}}", tick_lbls.join(",")));
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts
            .push("title style={font=\\small\\bfseries, color=tofuInk, yshift=4pt}".to_string());
    }
    let cols = spec.components.len().min(4);
    axis_opts.push(format!(
        "legend style={{draw=none, fill=none, at={{(0.5,{})}}, anchor=south, legend columns={cols}, font=\\scriptsize, /tikz/every even column/.append style={{column sep=6pt}}}}",
        if spec.title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            "1.14"
        } else {
            "1.04"
        }
    ));
    axis_opts.push("legend image code/.code={\\draw[#1, rounded corners=1pt] (0cm,-0.08cm) rectangle (0.26cm,0.12cm);}".to_string());

    let mut plots = Vec::new();
    let mut totals = vec![0.0_f64; n_cats];
    for (idx, comp) in spec.components.iter().enumerate() {
        let color = colors[idx % colors.len()].0;
        let fill_pct = if idx == 0 { 85 } else { 72 };
        let coords: Vec<String> = (0..n_cats)
            .map(|cidx| {
                let v = comp
                    .values
                    .get(cidx)
                    .copied()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(0.0);
                totals[cidx] += v;
                if spec.horizontal {
                    format!("({},{cidx})", fmt_num(v, 2))
                } else {
                    format!("({cidx},{})", fmt_num(v, 2))
                }
            })
            .collect();
        plots.push(format!(
            "\\addplot[fill={color}!{fill_pct}, draw=white, line width=0.6pt] coordinates {{{}}};\n\\addlegendentry{{{}}}",
            coords.join(" "),
            tex_escape_math_aware(&comp.name)
        ));
    }

    if spec.show_totals {
        for (cidx, &total_val) in totals.iter().enumerate() {
            let tot = fmt_num(total_val, 1);
            if spec.horizontal {
                plots.push(format!(
                    "\\node[anchor=west, xshift=3pt, font=\\scriptsize\\bfseries, color=tofuInk] at (axis cs:{tot},{cidx}) {{{tot}}};"
                ));
            } else {
                plots.push(format!(
                    "\\node[anchor=south, yshift=2pt, font=\\scriptsize\\bfseries, color=tofuInk] at (axis cs:{cidx},{tot}) {{{tot}}};"
                ));
            }
        }
    }

    format!(
        "\\begin{{tikzpicture}}\n\
         \\begin{{axis}}[\n  {}\n]\n\
         {}\n\
         \\end{{axis}}\n\
         \\end{{tikzpicture}}",
        axis_opts.join(",\n  "),
        plots.join("\n")
    )
}

// ── 3. Pareto Frontier / Efficiency-vs-Performance Scatter Plot ──────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoPoint {
    pub label: String,
    pub cost: f64,
    pub score: f64,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub family: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParetoPlotSpec {
    pub xlabel: String,
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub lower_cost_better: bool,
    #[serde(default)]
    pub higher_score_better: bool,
    #[serde(default)]
    pub log_x: bool,
    pub points: Vec<ParetoPoint>,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub height_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Exact distance-based penalty between an axis-aligned rectangle `(x0, y0, x1, y1)`
/// and a line segment `(ax, ay) -> (bx, by)` by sampling along the segment.
fn segment_intersects_box(a: (f64, f64), b: (f64, f64), box_rect: (f64, f64, f64, f64)) -> f64 {
    let (x0, y0, x1, y1) = box_rect;
    let margin = 0.015;
    let bx0 = x0 - margin;
    let by0 = y0 - margin;
    let bx1 = x1 + margin;
    let by1 = y1 + margin;
    let steps = 24usize;
    let mut hits = 0usize;
    for s in 1..steps {
        let t = (s as f64) / (steps as f64);
        let px = a.0 + t * (b.0 - a.0);
        let py = a.1 + t * (b.1 - a.1);
        if px >= bx0 && px <= bx1 && py >= by0 && py <= by1 {
            hits += 1;
        }
    }
    (hits as f64) / (steps as f64)
}

/// Render a GQA-style direct-labeled Pareto frontier plot (cost vs quality)
/// with automatic non-dominated frontier curve, 2D label collision avoidance against
/// points, other labels, badge, AND frontier curve segments, plus `"Better"` directional cue.
pub fn render_pareto_plot_tex(spec: &ParetoPlotSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(4.7);

    let lower_x = spec.lower_cost_better;
    let higher_y = spec.higher_score_better;

    let valid: Vec<&ParetoPoint> = spec
        .points
        .iter()
        .filter(|p| p.cost.is_finite() && p.score.is_finite())
        .collect();
    let mut frontier: Vec<&ParetoPoint> = valid
        .iter()
        .copied()
        .filter(|p| {
            !valid.iter().any(|q| {
                let x_better = if lower_x {
                    q.cost <= p.cost
                } else {
                    q.cost >= p.cost
                };
                let y_better = if higher_y {
                    q.score >= p.score
                } else {
                    q.score <= p.score
                };
                let strictly = (if lower_x {
                    q.cost < p.cost
                } else {
                    q.cost > p.cost
                }) || (if higher_y {
                    q.score > p.score
                } else {
                    q.score < p.score
                });
                x_better && y_better && strictly
            })
        })
        .collect();
    frontier.sort_by(|a, b| a.cost.total_cmp(&b.cost));

    let mut axis_opts = vec![
        "scale only axis".to_string(),
        format!("width={width:.2}cm"),
        format!("height={height:.2}cm"),
        "axis x line*=bottom".to_string(),
        "axis y line*=left".to_string(),
        "axis line style={tofuInk!85, line width=0.7pt}".to_string(),
        "tick align=outside".to_string(),
        "tick label style={font=\\footnotesize, color=tofuInk}".to_string(),
        "label style={font=\\small, color=tofuInk}".to_string(),
        "grid=major".to_string(),
        "grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string(),
        "enlarge x limits=0.14".to_string(),
        "enlarge y limits=0.18".to_string(),
        "clip=false".to_string(),
        format!("xlabel={{{}}}", tex_escape_math_aware(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape_math_aware(&spec.ylabel)),
    ];
    if spec.log_x {
        axis_opts.push("xmode=log".to_string());
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts.push("title style={font=\\small\\bfseries, color=tofuInk}".to_string());
    }

    let mut body = Vec::new();
    if frontier.len() >= 2 {
        let fcoords: Vec<String> = frontier
            .iter()
            .map(|p| format!("({},{})", fmt_num(p.cost, 4), fmt_num(p.score, 4)))
            .collect();
        body.push(format!(
            "\\addplot[color=tofuPrimary!55, dashed, line width=1.0pt, no markers] coordinates {{{}}};",
            fcoords.join(" ")
        ));
    }

    let to_x = |c: f64| if spec.log_x { c.max(1e-9).ln() } else { c };
    let xmin_raw = valid
        .iter()
        .map(|p| to_x(p.cost))
        .fold(f64::INFINITY, f64::min);
    let xmax_raw = valid
        .iter()
        .map(|p| to_x(p.cost))
        .fold(f64::NEG_INFINITY, f64::max);
    let ymin_raw = valid.iter().map(|p| p.score).fold(f64::INFINITY, f64::min);
    let ymax_raw = valid
        .iter()
        .map(|p| p.score)
        .fold(f64::NEG_INFINITY, f64::max);
    let x_span = (xmax_raw - xmin_raw).max(1e-6);
    let y_span = (ymax_raw - ymin_raw).max(1e-6);
    let x_lo = xmin_raw - 0.14 * x_span;
    let x_hi = xmax_raw + 0.14 * x_span;
    let y_lo = ymin_raw - 0.18 * y_span;
    let y_hi = ymax_raw + 0.18 * y_span;
    let norm_x = |c: f64| (to_x(c) - x_lo) / (x_hi - x_lo);
    let norm_y = |s: f64| (s - y_lo) / (y_hi - y_lo);

    // Precompute normalized Pareto frontier line segments so labels avoid crossing them.
    let frontier_segs: Vec<((f64, f64), (f64, f64))> = frontier
        .windows(2)
        .map(|w| {
            (
                (norm_x(w[0].cost), norm_y(w[0].score)),
                (norm_x(w[1].cost), norm_y(w[1].score)),
            )
        })
        .collect();

    let (corner_x, corner_y, badge_anchor, arrow, badge_box) = match (lower_x, higher_y) {
        (true, true) => (
            "0.03",
            "0.97",
            "north west",
            "$\\nwarrow$ Better",
            (0.01_f64, 0.85_f64, 0.30_f64, 1.00_f64),
        ),
        (false, true) => (
            "0.97",
            "0.97",
            "north east",
            "Better $\\nearrow$",
            (0.70_f64, 0.85_f64, 0.99_f64, 1.00_f64),
        ),
        (true, false) => (
            "0.03",
            "0.03",
            "south west",
            "$\\swarrow$ Better",
            (0.01_f64, 0.00_f64, 0.30_f64, 0.15_f64),
        ),
        (false, false) => (
            "0.97",
            "0.03",
            "south east",
            "Better $\\searrow$",
            (0.70_f64, 0.00_f64, 0.99_f64, 0.15_f64),
        ),
    };

    let mut occupied: Vec<(f64, f64, f64, f64)> = vec![badge_box];
    for p in &valid {
        let px = norm_x(p.cost);
        let py = norm_y(p.score);
        occupied.push((px - 0.035, py - 0.045, px + 0.035, py + 0.045));
    }

    let boxes_overlap = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| -> f64 {
        let ix = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
        let iy = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
        ix * iy
    };

    let mut family_map: HashMap<String, usize> = HashMap::new();
    let mut next_fam = 1usize;
    let mut ordered_pts = valid.clone();
    ordered_pts.sort_by(|a, b| {
        (!a.is_ours)
            .cmp(&(!b.is_ours))
            .then_with(|| a.cost.total_cmp(&b.cost))
    });

    // Candidate placements: (anchor, xshift_pt, yshift_pt, dx_dir, dy_dir, needs_leader)
    let candidates: &[(&str, f64, f64, i8, i8, bool)] = &[
        ("west", 6.0, 0.0, 1, 0, false),
        ("east", -6.0, 0.0, -1, 0, false),
        ("south", 0.0, 6.0, 0, 1, false),
        ("north", 0.0, -6.0, 0, -1, false),
        ("south west", 5.0, 5.0, 1, 1, false),
        ("north west", 5.0, -5.0, 1, -1, false),
        ("south east", -5.0, 5.0, -1, 1, false),
        ("north east", -5.0, -5.0, -1, -1, false),
        ("south", 0.0, 13.0, 0, 1, true),
        ("north", 0.0, -13.0, 0, -1, true),
        ("west", 14.0, 6.0, 1, 0, true),
        ("west", 14.0, -8.0, 1, 0, true),
        ("north west", 9.0, -12.0, 1, -1, true),
        ("south west", 9.0, 12.0, 1, 1, true),
        ("north east", -9.0, -12.0, -1, -1, true),
        ("south east", -9.0, 12.0, -1, 1, true),
    ];

    for (idx, p) in ordered_pts.iter().enumerate() {
        let (color, mark, scale) = if p.is_ours {
            (colors[0].0, "pentagon*", "1.50")
        } else {
            let fam_key = p.family.clone().unwrap_or_else(|| p.label.clone());
            let cidx = *family_map.entry(fam_key).or_insert_with(|| {
                let c = next_fam;
                next_fam += 1;
                c
            });
            (colors[cidx % colors.len()].0, "*", "1.15")
        };
        body.push(format!(
            "\\addplot[only marks, mark={mark}, mark options={{draw={color}, fill={color}, scale={scale}}}] coordinates {{({},{})}};",
            fmt_num(p.cost, 4),
            fmt_num(p.score, 4)
        ));

        let px = norm_x(p.cost);
        let py = norm_y(p.score);
        let char_w_cm = if p.is_ours { 0.148 } else { 0.135 };
        let lw = ((p.label.chars().count() as f64) * char_w_cm + 0.20) / width;
        let lh = 0.44 / height;

        let mut best_cand = candidates[0];
        let mut best_box = (px, py, px + lw, py + lh);
        let mut best_penalty = f64::INFINITY;

        for (c_rank, &cand) in candidates.iter().enumerate() {
            let (_anc, xs_pt, ys_pt, dx_dir, dy_dir, leader) = cand;
            let cx = px + (xs_pt * 0.03528) / width;
            let cy = py + (ys_pt * 0.03528) / height;
            let (bx0, bx1) = match dx_dir {
                1 => (cx, cx + lw),
                -1 => (cx - lw, cx),
                _ => (cx - 0.5 * lw, cx + 0.5 * lw),
            };
            let (by0, by1) = match dy_dir {
                1 => (cy, cy + lh),
                -1 => (cy - lh, cy),
                _ => (cy - 0.5 * lh, cy + 0.5 * lh),
            };
            let cand_box = (bx0 - 0.012, by0 - 0.014, bx1 + 0.012, by1 + 0.014);
            let mut penalty = (c_rank as f64) * 0.0004 + if leader { 0.015 } else { 0.0 };
            for &occ in &occupied {
                penalty += 30.0 * boxes_overlap(cand_box, occ);
            }
            // Strongly penalize crossing or resting on the dashed Pareto frontier polyline!
            for &(sa, sb) in &frontier_segs {
                penalty += 4.5 * segment_intersects_box(sa, sb, cand_box);
            }
            if bx0 < 0.01 {
                penalty += (0.01 - bx0) * 6.5;
            }
            if bx1 > 0.99 {
                penalty += (bx1 - 0.99) * 6.5;
            }
            if by0 < 0.01 {
                penalty += (0.01 - by0) * 6.5;
            }
            if by1 > 0.99 {
                penalty += (by1 - 0.99) * 6.5;
            }
            if penalty < best_penalty {
                best_penalty = penalty;
                best_cand = cand;
                best_box = cand_box;
            }
        }
        occupied.push(best_box);

        let (anc, xs_pt, ys_pt, _, _, leader) = best_cand;
        let text = if p.is_ours {
            format!("\\textbf{{{}}}", tex_escape_math_aware(&p.label))
        } else {
            tex_escape_math_aware(&p.label)
        };
        let text_color = if p.is_ours { "tofuPrimary" } else { "tofuInk" };
        let node_id = format!("plbl{idx}");
        body.push(format!(
            "\\node[anchor={anc}, xshift={xs_pt:.1}pt, yshift={ys_pt:.1}pt, font=\\scriptsize, color={text_color}, fill=white, fill opacity=0.84, text opacity=1, inner sep=1.2pt, rounded corners=1pt] ({node_id}) at (axis cs:{},{}) {{{text}}};",
            fmt_num(p.cost, 4),
            fmt_num(p.score, 4)
        ));
        if leader {
            body.push(format!(
                "\\draw[tofuMuted!75, line width=0.5pt] (axis cs:{},{}) -- ({node_id});",
                fmt_num(p.cost, 4),
                fmt_num(p.score, 4)
            ));
        }
    }

    body.push(format!(
        "\\node[anchor={badge_anchor}, font=\\scriptsize\\bfseries, color=tofuPrimary, fill=tofuTintBlue, draw=tofuPrimary!35, rounded corners=2pt, inner sep=2.5pt] at (rel axis cs:{corner_x},{corner_y}) {{{arrow}}};"
    ));

    format!(
        "\\begin{{tikzpicture}}\n\
         \\begin{{axis}}[\n  {}\n]\n\
         {}\n\
         \\end{{axis}}\n\
         \\end{{tikzpicture}}",
        axis_opts.join(",\n  "),
        body.join("\n")
    )
}

// ── 4. Multi-Panel Side-by-Side Groupplot (CoT / NeurIPS style) ──────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiPanelSpec {
    pub panels: Vec<LineChartSpec>,
    #[serde(default)]
    pub palette: Option<String>,
    #[serde(default)]
    pub panel_width_cm: Option<f64>,
    #[serde(default)]
    pub panel_height_cm: Option<f64>,
}

/// Render 2–3 aligned side-by-side scaling/comparison plots sharing a single clean
/// top-centered horizontal legend, with full CI band (`fill between`) and reference-line
/// support per panel.
pub fn render_multipanel_line_tex(spec: &MultiPanelSpec) -> String {
    if spec.panels.is_empty() {
        return String::new();
    }
    if spec.panels.len() == 1 {
        return render_line_chart_tex(&spec.panels[0]);
    }
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let n = spec.panels.len().min(3);
    let pw = spec
        .panel_width_cm
        .unwrap_or(if n == 2 { 6.3 } else { 4.1 });
    let ph = spec.panel_height_cm.unwrap_or(3.9);
    let has_any_title = spec
        .panels
        .iter()
        .take(n)
        .any(|p| p.title.as_deref().is_some_and(|s| !s.trim().is_empty()));

    let mut series_meta: Vec<(String, bool)> = Vec::new();
    for panel in spec.panels.iter().take(n) {
        for s in &panel.series {
            if !series_meta.iter().any(|(name, _)| name == &s.name) {
                series_meta.push((s.name.clone(), s.is_ours));
            }
        }
    }
    series_meta.sort_by_key(|(_, is_ours)| !*is_ours);
    let legend_cols = series_meta.len().clamp(1, 4);

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}\n");
    out.push_str(&format!(
        "\\begin{{groupplot}}[\n\
           group style={{group size={n} by 1, horizontal sep=1.45cm}},\n\
           scale only axis,\n\
           width={pw:.2}cm, height={ph:.2}cm,\n\
           axis x line*=bottom, axis y line*=left,\n\
           axis line style={{tofuInk!85, line width=0.65pt}},\n\
           tick align=outside,\n\
           tick label style={{font=\\scriptsize, color=tofuInk}},\n\
           label style={{font=\\footnotesize, color=tofuInk}},\n\
           title style={{font=\\footnotesize\\bfseries, color=tofuInk, yshift=2pt}},\n\
           grid=major,\n\
           grid style={{dashed, tofuBorder!80, line width=0.4pt}},\n\
           enlarge x limits=0.06, enlarge y limits=0.12,\n\
         ]\n"
    ));

    for (pidx, panel) in spec.panels.iter().take(n).enumerate() {
        let mut opts = vec![
            format!("xlabel={{{}}}", tex_escape_math_aware(&panel.xlabel)),
            format!("ylabel={{{}}}", tex_escape_math_aware(&panel.ylabel)),
        ];
        if let Some(title) = panel.title.as_deref().filter(|s| !s.trim().is_empty()) {
            opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        }
        if panel.log_x {
            opts.push("xmode=log".to_string());
        }
        if pidx == 0 && !series_meta.is_empty() {
            opts.push(format!(
                "legend to name=tofuSharedLegend,\n  legend style={{draw=none, fill=none, legend columns={legend_cols}, font=\\footnotesize, /tikz/every even column/.append style={{column sep=8pt}}}}"
            ));
        }
        out.push_str(&format!("\\nextgroupplot[\n  {}\n]\n", opts.join(",\n  ")));
        let mut x_min = f64::INFINITY;
        let mut x_max = f64::NEG_INFINITY;
        for (rank, (sname, is_ours)) in series_meta.iter().enumerate() {
            let Some(s) = panel.series.iter().find(|cand| &cand.name == sname) else {
                continue;
            };
            let color = colors[rank % colors.len()].0;
            let mark = SERIES_MARKS[rank % SERIES_MARKS.len()];
            let lw = if *is_ours { "1.7pt" } else { "1.1pt" };
            let ms = if *is_ours { "2.1pt" } else { "1.6pt" };
            let has_err = s
                .points
                .iter()
                .any(|p| p.err.is_some_and(|e| e.is_finite() && e > 0.0));
            if has_err {
                let hi: Vec<String> = s
                    .points
                    .iter()
                    .filter(|p| p.x.is_finite() && p.y.is_finite())
                    .map(|p| {
                        let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                        format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y + e, 4))
                    })
                    .collect();
                let lo: Vec<String> = s
                    .points
                    .iter()
                    .filter(|p| p.x.is_finite() && p.y.is_finite())
                    .map(|p| {
                        let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                        format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y - e, 4))
                    })
                    .collect();
                out.push_str(&format!(
                    "\\addplot[name path=mp_hi_{pidx}_{rank}, draw=none, forget plot] coordinates {{{}}};\n\
                     \\addplot[name path=mp_lo_{pidx}_{rank}, draw=none, forget plot] coordinates {{{}}};\n\
                     \\addplot[fill={color}, fill opacity=0.14, forget plot] fill between[of=mp_hi_{pidx}_{rank} and mp_lo_{pidx}_{rank}];\n",
                    hi.join(" "),
                    lo.join(" ")
                ));
            }
            let coords: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| {
                    x_min = x_min.min(p.x);
                    x_max = x_max.max(p.x);
                    format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y, 4))
                })
                .collect();
            if coords.is_empty() {
                continue;
            }
            out.push_str(&format!(
                "\\addplot[color={color}, line width={lw}, mark={mark}, mark size={ms}, mark options={{solid, fill={color}}}] coordinates {{{}}};\n",
                coords.join(" ")
            ));
            if pidx == 0 {
                let lbl = if *is_ours {
                    format!("\\textbf{{{}}}", tex_escape_math_aware(sname))
                } else {
                    tex_escape_math_aware(sname)
                };
                out.push_str(&format!("\\addlegendentry{{{lbl}}}\n"));
            }
        }
        if let Some((_, ref_y)) = &panel.reference_line {
            if x_min.is_finite() && x_max.is_finite() && ref_y.is_finite() {
                out.push_str(&format!(
                    "\\addplot[color=tofuMuted, dashed, line width=0.95pt, no markers, forget plot] coordinates {{({},{}) ({},{})}};\n",
                    fmt_num(x_min, 4),
                    fmt_num(*ref_y, 4),
                    fmt_num(x_max, 4),
                    fmt_num(*ref_y, 4)
                ));
            }
        }
    }
    out.push_str("\\end{groupplot}\n");
    if !series_meta.is_empty() {
        let leg_yshift = if has_any_title { "24pt" } else { "8pt" };
        out.push_str(&format!(
            "\\node[anchor=south, yshift={leg_yshift}] at ($(group c1r1.north west)!0.5!(group c{n}r1.north east)$) {{\\pgfplotslegendfromname{{tofuSharedLegend}}}};\n"
        ));
    }
    out.push_str("\\end{tikzpicture}");
    out
}

// ── 5. Sensitivity / Attention Heatmap Matrix with WCAG Contrast & Colorbar ─

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatmapSpec {
    #[serde(default)]
    pub title: Option<String>,
    pub row_labels: Vec<String>,
    pub col_labels: Vec<String>,
    pub values: Vec<Vec<f64>>,
    #[serde(default)]
    pub highlight_row: Option<usize>,
    #[serde(default)]
    pub higher_is_better: Option<bool>,
    #[serde(default = "default_true")]
    pub show_colorbar: bool,
    #[serde(default)]
    pub decimals: Option<usize>,
    #[serde(default)]
    pub palette: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Render a crisp pure-TikZ sensitivity/pairwise heatmap matrix with perceptual tint
/// scaling, WCAG 2.1 optimal text contrast, highlighted global optimum cell border,
/// optional compact vertical colorbar, and full-width centered title.
pub fn render_heatmap_tex(spec: &HeatmapSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let decimals = spec.decimals.unwrap_or(1);
    let mut vmin = f64::INFINITY;
    let mut vmax = f64::NEG_INFINITY;
    let mut best_cell: Option<(usize, usize, f64)> = None;
    let higher = spec.higher_is_better.unwrap_or(true);
    for (ridx, row) in spec.values.iter().enumerate() {
        for (cidx, &v) in row.iter().enumerate() {
            if v.is_finite() {
                vmin = vmin.min(v);
                vmax = vmax.max(v);
                let is_better = match best_cell {
                    None => true,
                    Some((_, _, bv)) => {
                        if higher {
                            v > bv
                        } else {
                            v < bv
                        }
                    }
                };
                if is_better {
                    best_cell = Some((ridx, cidx, v));
                }
            }
        }
    }
    if !vmin.is_finite() || !vmax.is_finite() {
        return String::new();
    }
    let span = (vmax - vmin).max(1e-9);
    let cell_w = 1.32_f64;
    let cell_h = 0.68_f64;
    let n_cols = spec
        .col_labels
        .len()
        .max(spec.values.first().map_or(0, Vec::len));
    let n_rows = spec.values.len();

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n  cell/.style={rectangle, minimum width=1.26cm, minimum height=0.64cm, draw=white, line width=0.8pt, inner sep=0pt, font=\\footnotesize}\n]\n");

    for (cidx, col) in spec.col_labels.iter().enumerate() {
        let x = (cidx as f64) * cell_w;
        out.push_str(&format!(
            "\\node[font=\\footnotesize\\bfseries, color=tofuInk, anchor=south] at ({x:.2}, 0.42) {{{}}};\n",
            tex_escape_math_aware(col)
        ));
    }

    for (ridx, row) in spec.values.iter().enumerate() {
        let y = -(ridx as f64) * cell_h;
        let is_hl = spec.highlight_row == Some(ridx);
        if let Some(rlbl) = spec.row_labels.get(ridx) {
            let lbl = if is_hl {
                format!("\\textbf{{{}}}", tex_escape_math_aware(rlbl))
            } else {
                tex_escape_math_aware(rlbl)
            };
            let rcol = if is_hl { "tofuPrimary" } else { "tofuInk" };
            out.push_str(&format!(
                "\\node[font=\\footnotesize, color={rcol}, anchor=east] at (-0.76, {y:.2}) {{{lbl}}};\n"
            ));
        }
        for (cidx, &v) in row.iter().enumerate() {
            let x = (cidx as f64) * cell_w;
            let norm = ((v - vmin) / span).clamp(0.0, 1.0);
            let pct_f = 10.0 + norm * 84.0;
            let pct = pct_f.round() as i64;
            let text_col = heatmap_text_color(palette, pct_f);
            let is_best = best_cell.is_some_and(|(br, bc, _)| br == ridx && bc == cidx);
            let txt = if is_hl || is_best {
                format!("\\textbf{{{}}}", fmt_num(v, decimals))
            } else {
                fmt_num(v, decimals)
            };
            let extra_border = if is_best {
                ", draw=tofuGold, line width=1.25pt"
            } else {
                ""
            };
            out.push_str(&format!(
                "\\node[cell, fill=tofuPrimary!{pct}!tofuTintGray, text={text_col}{extra_border}] at ({x:.2}, {y:.2}) {{{txt}}};\n"
            ));
        }
    }

    // Optional compact vertical scale bar on the right of the matrix.
    if spec.show_colorbar && n_rows >= 2 && n_cols >= 1 {
        let bar_x = ((n_cols - 1) as f64) * cell_w + 0.96;
        let top_y = 0.30_f64;
        let bot_y = -((n_rows - 1) as f64) * cell_h - 0.30;
        out.push_str(&format!(
            "\\shade[top color=tofuPrimary!94!tofuTintGray, bottom color=tofuPrimary!10!tofuTintGray, draw=tofuBorder, line width=0.5pt] ({bar_x:.2}, {bot_y:.2}) rectangle ({:.2}, {top_y:.2});\n\
             \\node[anchor=west, font=\\scriptsize, color=tofuInk] at ({:.2}, {top_y:.2}) {{{}}};\n\
             \\node[anchor=west, font=\\scriptsize, color=tofuInk] at ({:.2}, {bot_y:.2}) {{{}}};\n",
            bar_x + 0.24,
            bar_x + 0.30,
            fmt_num(vmax, decimals),
            bar_x + 0.30,
            fmt_num(vmin, decimals),
        ));
    }

    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!(
            "\\node[font=\\small\\bfseries, color=tofuInk, anchor=north, yshift=-6pt] at (current bounding box.south) {{{}}};\n",
            tex_escape_math_aware(title)
        ));
    }
    out.push_str("\\end{tikzpicture}");
    out
}

// ── 5b. Multi-Axis Capability Radar / Spider Plot ────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadarSeries {
    pub name: String,
    pub values: Vec<f64>,
    #[serde(default)]
    pub is_ours: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadarChartSpec {
    pub axes: Vec<String>,
    #[serde(default)]
    pub min_val: Option<f64>,
    #[serde(default)]
    pub max_val: Option<f64>,
    pub series: Vec<RadarSeries>,
    #[serde(default)]
    pub radius_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a pure-TikZ vector multi-benchmark radar/spider plot (ubiquitous in
/// 2024–2026 foundation-model & multi-task CCF-A papers such as NSA, DeepSeek-V3/R1).
pub fn render_radar_chart_tex(spec: &RadarChartSpec) -> String {
    let k = spec.axes.len();
    if k < 3 || spec.series.is_empty() {
        return String::new();
    }
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let radius = spec.radius_cm.unwrap_or(2.35);

    let mut dmin = f64::INFINITY;
    let mut dmax = f64::NEG_INFINITY;
    for s in &spec.series {
        for &v in &s.values {
            if v.is_finite() {
                dmin = dmin.min(v);
                dmax = dmax.max(v);
            }
        }
    }
    if !dmin.is_finite() || !dmax.is_finite() {
        return String::new();
    }
    let vmin = spec.min_val.unwrap_or((dmin * 0.85).floor().min(0.0));
    let vmax = spec.max_val.unwrap_or((dmax * 1.05).ceil());
    let span = (vmax - vmin).max(1e-6);

    let mut ordered: Vec<(usize, &RadarSeries)> = spec.series.iter().enumerate().collect();
    ordered.sort_by_key(|(idx, s)| (!s.is_ours, *idx));

    let angle_deg = |idx: usize| -> f64 { 90.0 - (idx as f64) * 360.0 / (k as f64) };

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[font=\\sffamily\\scriptsize]\n");

    // Concentric polygon webs (4 rings)
    for ring in 1..=4 {
        let frac = (ring as f64) / 4.0;
        let r = radius * frac;
        let pts: Vec<String> = (0..k)
            .map(|i| format!("({:.1}:{r:.3}cm)", angle_deg(i)))
            .collect();
        let style = if ring == 4 {
            "tofuBorder, line width=0.65pt"
        } else {
            "tofuBorder!75, densely dashed, line width=0.45pt"
        };
        out.push_str(&format!(
            "  \\draw[{style}] {} -- cycle;\n",
            pts.join(" -- ")
        ));
        let ring_val = vmin + frac * span;
        out.push_str(&format!(
            "  \\node[font=\\scriptsize, color=tofuMuted, anchor=south west, inner sep=1pt] at (90:{r:.3}cm) {{{}}};\n",
            fmt_num(ring_val, 0)
        ));
    }

    // Radial spokes & non-overlapping axis labels
    for (i, axis_lbl) in spec.axes.iter().enumerate() {
        let ang = angle_deg(i);
        let rad = ang.to_radians();
        out.push_str(&format!(
            "  \\draw[tofuBorder!85, line width=0.5pt] (0,0) -- ({ang:.1}:{radius:.3}cm);\n"
        ));
        let lbl_r = radius + 0.30;
        let cos_a = rad.cos();
        let sin_a = rad.sin();
        let anchor = if cos_a.abs() < 0.22 {
            if sin_a >= 0.0 {
                "south"
            } else {
                "north"
            }
        } else if cos_a > 0.0 {
            if sin_a > 0.35 {
                "south west"
            } else if sin_a < -0.35 {
                "north west"
            } else {
                "west"
            }
        } else if sin_a > 0.35 {
            "south east"
        } else if sin_a < -0.35 {
            "north east"
        } else {
            "east"
        };
        out.push_str(&format!(
            "  \\node[anchor={anchor}, font=\\footnotesize\\bfseries, color=tofuInk] at ({ang:.1}:{lbl_r:.3}cm) {{{}}};\n",
            tex_escape_math_aware(axis_lbl)
        ));
    }

    // Series polygons (draw baselines first, `Ours` last on top!)
    for (rank, (_, s)) in ordered.iter().enumerate().rev() {
        let color = colors[rank % colors.len()].0;
        let pts: Vec<String> = (0..k)
            .map(|i| {
                let v = s.values.get(i).copied().unwrap_or(vmin);
                let frac = ((v - vmin) / span).clamp(0.05, 1.0);
                format!("({:.1}:{:.3}cm)", angle_deg(i), radius * frac)
            })
            .collect();
        let (lw, fill_op, dash) = if s.is_ours {
            ("1.65pt", "0.18", "")
        } else {
            ("1.05pt", "0.06", ", densely dashed")
        };
        out.push_str(&format!(
            "  \\filldraw[draw={color}, fill={color}, fill opacity={fill_op}, line width={lw}{dash}] {} -- cycle;\n",
            pts.join(" -- ")
        ));
        for pt in &pts {
            let dot_r = if s.is_ours { "2.1pt" } else { "1.5pt" };
            out.push_str(&format!("  \\fill[{color}] {pt} circle ({dot_r});\n"));
        }
    }

    // Clean top legend centered above the radar web
    let mut leg_items = Vec::new();
    for (rank, (_, s)) in ordered.iter().enumerate() {
        let color = colors[rank % colors.len()].0;
        let lbl = if s.is_ours {
            format!("\\textbf{{{}}}", tex_escape_math_aware(&s.name))
        } else {
            tex_escape_math_aware(&s.name)
        };
        let dash = if s.is_ours { "" } else { ", densely dashed" };
        leg_items.push(format!(
            "\\tikz[baseline=-0.5ex]\\draw[{color}, line width=1.4pt{dash}] (0,0) -- (0.38,0);\\,{lbl}"
        ));
    }
    let leg_y = radius + 0.92;
    out.push_str(&format!(
        "  \\node[anchor=south, font=\\footnotesize, color=tofuInk] at (0, {leg_y:.2}cm) {{{}}};\n",
        leg_items.join(" \\quad ")
    ));

    out.push_str("\\end{tikzpicture}");
    out
}

// ── 6. Deterministic Collision-Free Architecture & Paradigm Diagrams ─────

#[derive(Debug, Clone, Serialize)]
pub struct DiagramBlock {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Semantic role: `input` | `frozen` | `novel` | `invariant` | `output` | `failure`
    #[serde(default)]
    pub role: Option<String>,
}

impl<'de> Deserialize<'de> for DiagramBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::String(s) => Ok(Self {
                title: s,
                subtitle: None,
                role: None,
            }),
            Value::Object(map) => {
                let title = map
                    .get("title")
                    .or_else(|| map.get("label"))
                    .or_else(|| map.get("name"))
                    .or_else(|| map.get("text"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| serde::de::Error::custom("DiagramBlock missing `title`"))?
                    .to_string();
                let subtitle = map
                    .get("subtitle")
                    .or_else(|| map.get("sub"))
                    .or_else(|| map.get("detail"))
                    .or_else(|| map.get("desc"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let role = map.get("role").and_then(Value::as_str).map(str::to_owned);
                Ok(Self {
                    title,
                    subtitle,
                    role,
                })
            }
            _ => Err(serde::de::Error::custom(
                "DiagramBlock expects string or {title, subtitle?, role?}",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParadigmContrastSpec {
    #[serde(alias = "prior_label", alias = "before_title", alias = "left_title")]
    pub prior_title: String,
    #[serde(alias = "prior", alias = "before_steps", alias = "left_steps")]
    pub prior_steps: Vec<DiagramBlock>,
    #[serde(default, alias = "prior_callout", alias = "failure")]
    pub failure_callout: String,
    #[serde(alias = "ours_label", alias = "after_title", alias = "right_title")]
    pub ours_title: String,
    #[serde(alias = "ours", alias = "after_steps", alias = "right_steps")]
    pub ours_steps: Vec<DiagramBlock>,
    #[serde(default, alias = "ours_callout", alias = "success_callout")]
    pub invariant_callout: String,
    #[serde(default)]
    pub palette: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineStage {
    #[serde(alias = "name", alias = "title", alias = "label")]
    pub stage_name: String,
    #[serde(alias = "steps", alias = "nodes", alias = "items")]
    pub blocks: Vec<DiagramBlock>,
    #[serde(default)]
    pub edge_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedPipelineSpec {
    pub stages: Vec<PipelineStage>,
    #[serde(default, deserialize_with = "de_opt_residual_skip")]
    pub residual_skip: Option<(usize, usize, String)>,
    #[serde(default)]
    pub show_legend: bool,
    #[serde(default)]
    pub palette: Option<String>,
}

fn de_opt_residual_skip<'de, D>(deserializer: D) -> Result<Option<(usize, usize, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    let Some(v) = v else { return Ok(None) };
    match v {
        Value::Null | Value::Bool(false) => Ok(None),
        Value::Bool(true) => Ok(Some((0, usize::MAX, "Residual skip".to_string()))),
        Value::Array(arr) if arr.len() >= 2 => {
            let from = arr[0].as_u64().unwrap_or(0) as usize;
            let to = arr[1].as_u64().unwrap_or(usize::MAX as u64) as usize;
            let lbl = arr
                .get(2)
                .and_then(Value::as_str)
                .unwrap_or("Residual")
                .to_string();
            Ok(Some((from, to, lbl)))
        }
        Value::Object(map) => {
            let from = map.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
            let to = map
                .get("to")
                .and_then(Value::as_u64)
                .unwrap_or(usize::MAX as u64) as usize;
            let lbl = map
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("Residual")
                .to_string();
            Ok(Some((from, to, lbl)))
        }
        _ => Ok(None),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchitectureBranch {
    pub name: String,
    pub blocks: Vec<DiagramBlock>,
    #[serde(default)]
    pub edge_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchitectureFlowSpec {
    pub input: DiagramBlock,
    pub branches: Vec<ArchitectureBranch>,
    /// Fusion operator badge: e.g. `"$\\oplus$"`, `"$\\otimes$"`, `"Gate"`, `"Concat"`
    #[serde(default)]
    pub fusion_op: Option<String>,
    #[serde(default)]
    pub fusion_label: Option<String>,
    #[serde(default)]
    pub post_blocks: Vec<DiagramBlock>,
    pub output: DiagramBlock,
    #[serde(default)]
    pub residual_label: Option<String>,
    #[serde(default)]
    pub show_legend: bool,
    #[serde(default)]
    pub palette: Option<String>,
}

fn role_style(role: Option<&str>) -> &'static str {
    match role.map(|s| s.trim().to_lowercase()).as_deref() {
        Some("input" | "output" | "data") => "ioNode",
        Some("frozen" | "baseline" | "prior") => "frozenNode",
        Some("invariant" | "theory" | "guarantee") => "invNode",
        Some("failure" | "bottleneck" | "error") => "failNode",
        _ => "novelNode",
    }
}

fn format_block_label(b: &DiagramBlock) -> String {
    let clean_title = b.title.replace(['\n', '\r'], " ");
    let title = tex_escape_math_aware(clean_title.trim());
    match b
        .subtitle
        .as_deref()
        .map(|s| s.replace(['\n', '\r'], " "))
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sub) if !title.is_empty() => format!(
            "\\textbf{{{title}}}\\\\[1.8pt]{{\\scriptsize\\color{{tofuMuted}}{}}}",
            tex_escape_math_aware(sub)
        ),
        Some(sub) => format!(
            "{{\\scriptsize\\color{{tofuMuted}}{}}}",
            tex_escape_math_aware(sub)
        ),
        None => format!("\\textbf{{{title}}}"),
    }
}

/// Compute the minimum TikZ `text width` (cm) required so the longest single
/// unbreakable word or inline math expression in any block never triggers an
/// internal `Overfull \hbox` inside a diagram node.
fn min_block_text_width_cm(blocks: &[DiagramBlock], base_text_w: f64) -> f64 {
    let mut need = base_text_w;
    let measure = |raw: &str, char_cm: f64| -> f64 {
        let mut best = 0.0_f64;
        for tok in raw.split_whitespace() {
            let vis: usize = tok
                .chars()
                .filter(|c| !matches!(c, '$' | '{' | '}' | '\\' | '^' | '_'))
                .count();
            best = best.max((vis as f64) * char_cm + 0.18);
        }
        let parts: Vec<&str> = raw.split('$').collect();
        for (idx, seg) in parts.iter().enumerate() {
            if idx % 2 == 1 {
                let mut glyphs = 0.0_f64;
                let mut chars = seg.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        while chars.peek().is_some_and(|ch| ch.is_ascii_alphabetic()) {
                            chars.next();
                        }
                        glyphs += 1.3;
                    } else if !matches!(c, '{' | '}' | '^' | '_' | ' ') {
                        glyphs += 1.0;
                    }
                }
                best = best.max(glyphs * (char_cm * 0.92) + 0.28);
            }
        }
        best
    };
    for b in blocks {
        need = need.max(measure(&b.title, 0.165));
        if let Some(sub) = b.subtitle.as_deref() {
            need = need.max(measure(sub, 0.132));
        }
    }
    need.clamp(base_text_w, 4.4)
}

/// Estimate uniform minimum height (cm) for a row of blocks so wrapped titles never
/// cause uneven box heights inside the same row.
fn uniform_row_height_cm(blocks: &[DiagramBlock], text_width_cm: f64) -> f64 {
    let chars_per_line = ((text_width_cm * 6.2).round() as usize).max(12);
    let mut max_lines = 1usize;
    for b in blocks {
        let t_lines = b.title.chars().count().div_ceil(chars_per_line).max(1);
        let s_lines = b
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(0, |s| s.chars().count().div_ceil(chars_per_line + 4).max(1));
        max_lines = max_lines.max(t_lines + s_lines);
    }
    (0.80 + (max_lines as f64) * 0.34).clamp(1.38, 2.35)
}

/// Shared clean TikZ node/arrow stylesheet inspired by SD3 (`2403.03206`),
/// GraphRAG (`2404.16130`), NSA (`2502.11089`), and SimCLR (`2002.05709`).
fn diagram_tikz_styles() -> &'static str {
    "  >=Stealth,\n\
       font=\\sffamily\\footnotesize,\n\
       baseNode/.style={rectangle, rounded corners=4pt, align=center, inner xsep=7pt, inner ysep=6pt, minimum height=1.38cm, line width=0.8pt, text=tofuInk},\n\
       ioNode/.style={baseNode, fill=tofuTintGray, draw=tofuSlate!75},\n\
       frozenNode/.style={baseNode, fill=white, draw=tofuSlate!80, dashed},\n\
       novelNode/.style={baseNode, fill=tofuTintBlue, draw=tofuPrimary, line width=1.0pt},\n\
       invNode/.style={baseNode, fill=tofuTintTeal, draw=tofuTeal, line width=1.0pt},\n\
       failNode/.style={baseNode, fill=tofuTintCoral, draw=tofuAccent, line width=1.0pt},\n\
       opNode/.style={circle, fill=tofuTintBlue, draw=tofuPrimary, line width=1.0pt, minimum size=0.82cm, inner sep=1pt, font=\\bfseries\\small, text=tofuPrimary},\n\
       flowArrow/.style={->, line width=0.95pt, color=tofuInk!80, shorten >=2pt, shorten <=2pt},\n\
       skipArrow/.style={->, line width=0.95pt, densely dashed, color=tofuPrimary, shorten >=2pt, shorten <=2pt},\n\
       badgeFail/.style={rectangle, rounded corners=3pt, fill=tofuTintCoral, draw=tofuAccent!80, text=tofuAccent, font=\\sffamily\\scriptsize\\bfseries, inner xsep=6pt, inner ysep=3pt},\n\
       badgeInv/.style={rectangle, rounded corners=3pt, fill=tofuTintTeal, draw=tofuTeal!85, text=tofuTeal, font=\\sffamily\\scriptsize\\bfseries, inner xsep=6pt, inner ysep=3pt}"
}

/// Render a crisp semantic legend strip (using sharp-corner swatches so dashed borders
/// never fragment at small sizes).
fn render_diagram_legend(mid_x: f64, ly: f64) -> String {
    format!(
        "  \\node[anchor=north, font=\\sffamily\\scriptsize, color=tofuInk] at ({mid_x:.2}, {ly:.2}) {{\
         \\tikz[baseline=0.1ex]\\draw[fill=tofuTintGray, draw=tofuSlate!80, line width=0.6pt] (0,0) rectangle (0.30,0.17);\\hspace{{0.45em}}Input/Output \\quad \
         \\tikz[baseline=0.1ex]\\draw[fill=white, draw=tofuSlate!85, densely dashed, line width=0.6pt] (0,0) rectangle (0.30,0.17);\\hspace{{0.45em}}Frozen/Baseline \\quad \
         \\tikz[baseline=0.1ex]\\draw[fill=tofuTintBlue, draw=tofuPrimary, line width=0.7pt] (0,0) rectangle (0.30,0.17);\\hspace{{0.45em}}Proposed Module \\quad \
         \\tikz[baseline=0.1ex]\\draw[fill=tofuTintTeal, draw=tofuTeal, line width=0.7pt] (0,0) rectangle (0.30,0.17);\\hspace{{0.45em}}Invariant/Guarantee}};\n"
    )
}

/// Render a guaranteed-collision-free two-row Figure 1 Paradigm-Contrast TikZ diagram
/// with equal-height boxes per row and math-aware labels.
pub fn render_paradigm_contrast_tex(spec: &ParadigmContrastSpec) -> String {
    let n_prior = spec.prior_steps.len().clamp(2, 5);
    let n_ours = spec.ours_steps.len().clamp(2, 5);
    let n_cols = n_prior.max(n_ours);
    let base_box_w = match n_cols {
        2 => 4.2,
        3 => 3.6,
        4 => 2.95,
        _ => 2.45,
    };
    let all_pc_blocks: Vec<DiagramBlock> = spec
        .prior_steps
        .iter()
        .take(n_prior)
        .chain(spec.ours_steps.iter().take(n_ours))
        .cloned()
        .collect();
    let text_w = min_block_text_width_cm(&all_pc_blocks, base_box_w - 0.35);
    let box_w = text_w + 0.35;
    let step_x = box_w + 0.95;
    let p_h = uniform_row_height_cm(
        &spec.prior_steps[..n_prior.min(spec.prior_steps.len())],
        text_w,
    );
    let o_h = uniform_row_height_cm(
        &spec.ours_steps[..n_ours.min(spec.ours_steps.len())],
        text_w,
    );
    let p_title_y = p_h * 0.5 + 0.45;
    let p_badge_y = -(p_h * 0.5 + 0.56);
    let y_ours = p_badge_y - 1.45 - o_h * 0.5 - 0.55;
    let o_title_y = y_ours + o_h * 0.5 + 0.45;
    let o_badge_y = y_ours - (o_h * 0.5 + 0.56);

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    // Center both rows symmetrically around x = 0 even when prior_steps.len() != ours_steps.len().
    let p_x0 = -((n_prior - 1) as f64) * step_x * 0.5;
    let mut prior_names = Vec::new();
    for (i, b) in spec.prior_steps.iter().take(n_prior).enumerate() {
        let x = p_x0 + (i as f64) * step_x;
        let style = if b.role.is_some() {
            role_style(b.role.as_deref())
        } else if i + 1 == n_prior {
            "failNode"
        } else {
            "frozenNode"
        };
        let name = format!("p{i}");
        out.push_str(&format!(
            "  \\node[{style}, text width={text_w:.2}cm, minimum height={p_h:.2}cm] ({name}) at ({x:.2}, 0) {{{}}};\n",
            format_block_label(b)
        ));
        prior_names.push(name);
    }
    for pair in prior_names.windows(2) {
        out.push_str(&format!(
            "  \\draw[flowArrow] ({}.east) -- ({}.west);\n",
            pair[0], pair[1]
        ));
    }
    let prior_heading = if spec.prior_title.trim_start().starts_with('(') {
        tex_escape_math_aware(&spec.prior_title)
    } else {
        format!("(a) {}", tex_escape_math_aware(&spec.prior_title))
    };
    out.push_str(&format!(
        "  \\node[badgeFail] (pbadge) at (0.00, {p_badge_y:.2}) {{{}}};\n",
        tex_escape_math_aware(&spec.failure_callout)
    ));
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, color=tofuAccent, anchor=west] (ptitle) at ({:.2}, {p_title_y:.2}) {{{prior_heading}}};\n",
        p_x0 - box_w * 0.5
    ));

    let o_x0 = -((n_ours - 1) as f64) * step_x * 0.5;
    let mut ours_names = Vec::new();
    for (i, b) in spec.ours_steps.iter().take(n_ours).enumerate() {
        let x = o_x0 + (i as f64) * step_x;
        let style = if b.role.is_some() {
            role_style(b.role.as_deref())
        } else if i == 0 {
            "ioNode"
        } else if i + 1 == n_ours {
            "invNode"
        } else {
            "novelNode"
        };
        let name = format!("o{i}");
        out.push_str(&format!(
            "  \\node[{style}, text width={text_w:.2}cm, minimum height={o_h:.2}cm] ({name}) at ({x:.2}, {y_ours:.2}) {{{}}};\n",
            format_block_label(b)
        ));
        ours_names.push(name);
    }
    for pair in ours_names.windows(2) {
        out.push_str(&format!(
            "  \\draw[flowArrow, color=tofuPrimary] ({}.east) -- ({}.west);\n",
            pair[0], pair[1]
        ));
    }
    let ours_heading = if spec.ours_title.trim_start().starts_with('(') {
        tex_escape_math_aware(&spec.ours_title)
    } else {
        format!("(b) {}", tex_escape_math_aware(&spec.ours_title))
    };
    out.push_str(&format!(
        "  \\node[badgeInv] (obadge) at (0.00, {o_badge_y:.2}) {{{}}};\n",
        tex_escape_math_aware(&spec.invariant_callout)
    ));
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, color=tofuPrimary, anchor=west] (otitle) at ({:.2}, {o_title_y:.2}) {{{ours_heading}}};\n",
        o_x0 - box_w * 0.5
    ));

    let p_fit: String = prior_names
        .iter()
        .map(|n| format!("({n})"))
        .collect::<Vec<_>>()
        .join(" ");
    let o_fit: String = ours_names
        .iter()
        .map(|n| format!("({n})"))
        .collect::<Vec<_>>()
        .join(" ");
    out.push_str(&format!(
        "  \\begin{{scope}}[on background layer]\n\
           \\node[rectangle, rounded corners=6pt, fill=tofuTintCoral!45, draw=tofuAccent!45, dashed, line width=0.75pt, inner sep=9pt, fit=(ptitle) {p_fit} (pbadge)] {{}};\n\
           \\node[rectangle, rounded corners=6pt, fill=tofuTintBlue!55, draw=tofuPrimary!55, line width=0.85pt, inner sep=9pt, fit=(otitle) {o_fit} (obadge)] {{}};\n\
         \\end{{scope}}\n\
         \\end{{tikzpicture}}"
    ));
    out
}

/// Render a guaranteed-collision-free multi-stage horizontal architecture diagram
/// with grouped tinted stage containers, aligned stacked sub-modules, labeled arrows,
/// optional overhead residual skip arc, and crisp semantic legend.
pub fn render_staged_pipeline_tex(spec: &StagedPipelineSpec) -> String {
    let n_stages = spec.stages.len().clamp(1, 5);
    let base_col_w = match n_stages {
        1..=3 => 3.55,
        4 => 2.95,
        _ => 2.45,
    };
    let all_blocks: Vec<DiagramBlock> = spec
        .stages
        .iter()
        .take(n_stages)
        .flat_map(|s| s.blocks.iter().cloned())
        .collect();
    let text_w = min_block_text_width_cm(&all_blocks, base_col_w - 0.35);
    let col_w = text_w + 0.35;
    let step_x = col_w + 2.25;
    let box_h = uniform_row_height_cm(&all_blocks, text_w);
    let row_gap = box_h + 0.58;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    let mut stage_fit_lists: Vec<(String, String)> = Vec::new();
    let mut stage_anchors: Vec<String> = Vec::new();
    let mut min_y = 0.0_f64;
    let mut max_top_y = f64::NEG_INFINITY;

    for (sidx, stage) in spec.stages.iter().take(n_stages).enumerate() {
        let x = (sidx as f64) * step_x;
        let mut node_refs = Vec::new();
        let n_blocks = stage.blocks.len().max(1);
        for (bidx, b) in stage.blocks.iter().enumerate() {
            let y = ((n_blocks as f64 - 1.0) * 0.5 - (bidx as f64)) * row_gap;
            min_y = min_y.min(y);
            let nid = format!("s{sidx}b{bidx}");
            let style = role_style(b.role.as_deref());
            out.push_str(&format!(
                "  \\node[{style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] ({nid}) at ({x:.2}, {y:.2}) {{{}}};\n",
                format_block_label(b)
            ));
            node_refs.push(format!("({nid})"));
            if bidx > 0 {
                out.push_str(&format!(
                    "  \\draw[flowArrow] (s{sidx}b{}.south) -- ({nid}.north);\n",
                    bidx - 1
                ));
            }
        }
        let top_y = ((n_blocks as f64 - 1.0) * 0.5) * row_gap + box_h * 0.5 + 0.48;
        max_top_y = max_top_y.max(top_y);
        let hdr = format!("sh{sidx}");
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, anchor=center] ({hdr}) at ({x:.2}, {top_y:.2}) {{{}}};\n",
            tex_escape_math_aware(&stage.stage_name)
        ));
        node_refs.push(format!("({hdr})"));
        let box_id = format!("stagebox{sidx}");
        stage_fit_lists.push((box_id.clone(), node_refs.join(" ")));
        stage_anchors.push(box_id);
    }

    out.push_str("  \\begin{scope}[on background layer]\n");
    for (idx, (box_id, fit_list)) in stage_fit_lists.iter().enumerate() {
        let fill = if idx % 2 == 0 {
            "tofuTintGray!75"
        } else {
            "tofuTintBlue!35"
        };
        out.push_str(&format!(
            "    \\node[rectangle, rounded corners=6pt, fill={fill}, draw=tofuBorder, line width=0.7pt, inner sep=8pt, fit={fit_list}] ({box_id}) {{}};\n"
        ));
    }
    out.push_str("  \\end{scope}\n");

    for sidx in 0..stage_anchors.len().saturating_sub(1) {
        let lbl = spec.stages[sidx]
            .edge_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(el) = lbl {
            out.push_str(&format!(
                "  \\draw[flowArrow, line width=1.1pt, color=tofuPrimary] ({}.east) -- node[above=3pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.90, text opacity=1, inner sep=1.5pt, rounded corners=2pt] {{{}}} ({}.west);\n",
                stage_anchors[sidx],
                tex_escape_math_aware(el),
                stage_anchors[sidx + 1]
            ));
        } else {
            out.push_str(&format!(
                "  \\draw[flowArrow, line width=1.1pt, color=tofuPrimary] ({}.east) -- ({}.west);\n",
                stage_anchors[sidx],
                stage_anchors[sidx + 1]
            ));
        }
    }

    if let Some((from_idx, to_idx_raw, ref skip_label)) = spec.residual_skip {
        let to_idx = to_idx_raw.min(stage_anchors.len().saturating_sub(1));
        if from_idx < stage_anchors.len() && to_idx < stage_anchors.len() && from_idx != to_idx {
            let from_box = &stage_anchors[from_idx];
            let to_box = &stage_anchors[to_idx];
            // Route overhead skip strictly above the tallest stage container so tall middle stages
            // (e.g. a 3-block stage between 2-block stages) are never intersected by the skip line!
            let skip_y = if max_top_y.is_finite() {
                max_top_y + 0.92
            } else {
                2.50
            };
            out.push_str(&format!(
                "  \\draw[skipArrow] ({from_box}.north) -- ({from_box}.north |- 0,{skip_y:.2}) -- node[midway, above=2pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary] {{{}}} ({to_box}.north |- 0,{skip_y:.2}) -- ({to_box}.north);\n",
                tex_escape_math_aware(skip_label)
            ));
        }
    }

    if spec.show_legend {
        let mid_x = ((n_stages.saturating_sub(1)) as f64) * step_x * 0.5;
        let ly = min_y - box_h * 0.5 - 0.85;
        out.push_str(&render_diagram_legend(mid_x, ly));
    }

    out.push_str("\\end{tikzpicture}");
    out
}

/// Render a guaranteed-collision-free multi-branch neural / system architecture diagram
/// (inspired by ACL 2025 Best Paper NSA Fig. 2 & CVPR 2025 Best Paper VGGT Fig. 2):
/// Input → parallel branches (in subtle frames) → circular math fusion operator →
/// post-fusion layers → Output, with optional overhead residual skip arc.
pub fn render_architecture_flow_tex(spec: &ArchitectureFlowSpec) -> String {
    let n_branches = spec.branches.len().clamp(1, 3);
    let max_branch_len = spec
        .branches
        .iter()
        .take(n_branches)
        .map(|b| b.blocks.len().clamp(1, 3))
        .max()
        .unwrap_or(1);

    let all_arch_blocks: Vec<DiagramBlock> = std::iter::once(&spec.input)
        .chain(
            spec.branches
                .iter()
                .take(n_branches)
                .flat_map(|b| b.blocks.iter().take(3)),
        )
        .chain(spec.post_blocks.iter().take(2))
        .chain(std::iter::once(&spec.output))
        .cloned()
        .collect();
    let text_w = min_block_text_width_cm(&all_arch_blocks, 2.35);
    let box_w = text_w + 0.35;
    let step_x = box_w + 0.92;
    let branch_gap_y = 2.20_f64;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    // Input node at x = 0, y = 0
    let in_style = role_style(spec.input.role.as_deref().or(Some("input")));
    out.push_str(&format!(
        "  \\node[{in_style}, text width={text_w:.2}cm] (arch_in) at (0, 0) {{{}}};\n",
        format_block_label(&spec.input)
    ));

    // Parallel branches centered vertically around y = 0
    let branch_start_x = step_x + 0.35;
    let mut branch_first_nodes = Vec::new();
    let mut branch_last_nodes = Vec::new();
    let mut branch_fits = Vec::new();
    let mut min_y = 0.0_f64;
    let mut max_y = 0.0_f64;

    for (bidx, branch) in spec.branches.iter().take(n_branches).enumerate() {
        let y = ((n_branches as f64 - 1.0) * 0.5 - (bidx as f64)) * branch_gap_y;
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        let n_blk = branch.blocks.len().clamp(1, 3);
        let mut refs = Vec::new();
        for (i, blk) in branch.blocks.iter().take(n_blk).enumerate() {
            let x = branch_start_x + (i as f64) * step_x;
            let nid = format!("br{bidx}n{i}");
            let style = role_style(blk.role.as_deref());
            out.push_str(&format!(
                "  \\node[{style}, text width={text_w:.2}cm] ({nid}) at ({x:.2}, {y:.2}) {{{}}};\n",
                format_block_label(blk)
            ));
            refs.push(format!("({nid})"));
            if i == 0 {
                branch_first_nodes.push(nid.clone());
            } else {
                out.push_str(&format!(
                    "  \\draw[flowArrow] (br{bidx}n{}.east) -- ({nid}.west);\n",
                    i - 1
                ));
            }
            if i + 1 == n_blk {
                branch_last_nodes.push((nid, branch.edge_label.clone()));
            }
        }
        let lbl_id = format!("brlbl{bidx}");
        let lbl_x = branch_start_x + ((n_blk - 1) as f64) * step_x * 0.5;
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuMuted, anchor=south] ({lbl_id}) at ({lbl_x:.2}, {:.2}) {{{}}};\n",
            y + 0.72,
            tex_escape_math_aware(&branch.name)
        ));
        refs.push(format!("({lbl_id})"));
        branch_fits.push((bidx, refs.join(" ")));
    }

    // Background branch frames
    let branch_tints = ["tofuTintBlue!30", "tofuTintTeal!35", "tofuTintAmber!40"];
    out.push_str("  \\begin{scope}[on background layer]\n");
    for (bidx, fit_list) in &branch_fits {
        let tint = branch_tints[*bidx % branch_tints.len()];
        out.push_str(&format!(
            "    \\node[rectangle, rounded corners=5pt, fill={tint}, draw=tofuBorder, densely dashed, line width=0.65pt, inner sep=6pt, fit={fit_list}] (brbox{bidx}) {{}};\n"
        ));
    }
    out.push_str("  \\end{scope}\n");

    // Fan-out arrows from Input to each branch start
    for first in &branch_first_nodes {
        out.push_str(&format!(
            "  \\draw[flowArrow, color=tofuPrimary] (arch_in.east) -- ++(0.38, 0) |- ({first}.west);\n"
        ));
    }

    // Fusion operator circle (generous clearance beyond dashed branch frames)
    let fusion_x = branch_start_x + ((max_branch_len - 1) as f64) * step_x + box_w * 0.5 + 1.95;
    let op_txt = spec
        .fusion_op
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("$\\oplus$");
    out.push_str(&format!(
        "  \\node[opNode] (arch_fuse) at ({fusion_x:.2}, 0) {{{}}};\n",
        tex_escape_math_aware(op_txt)
    ));
    if let Some(fl) = spec
        .fusion_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, anchor=north] at (arch_fuse.south) {{{}}};\n",
            tex_escape_math_aware(fl)
        ));
    }

    // Fan-in arrows from each branch tail to fusion circle (symmetric orthogonal bus)
    let bus_x = fusion_x - 0.75;
    for (last, edge_lbl) in &branch_last_nodes {
        if let Some(el) = edge_lbl.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.push_str(&format!(
                "  \\draw[flowArrow, color=tofuPrimary] ({last}.east) -- node[pos=0.66, above=1.5pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.92, text opacity=1, inner sep=1pt] {{{}}} ({bus_x:.2}, 0 |- {last}.east) |- (arch_fuse.west);\n",
                tex_escape_math_aware(el)
            ));
        } else {
            out.push_str(&format!(
                "  \\draw[flowArrow, color=tofuPrimary] ({last}.east) -- ({bus_x:.2}, 0 |- {last}.east) |- (arch_fuse.west);\n"
            ));
        }
    }

    // Optional post-fusion blocks
    let mut prev_anchor = "arch_fuse".to_string();
    let mut cur_x = fusion_x + 1.15 + box_w * 0.5;
    for (pidx, pb) in spec.post_blocks.iter().take(2).enumerate() {
        let nid = format!("post{pidx}");
        let style = role_style(pb.role.as_deref());
        out.push_str(&format!(
            "  \\node[{style}, text width={text_w:.2}cm] ({nid}) at ({cur_x:.2}, 0) {{{}}};\n",
            format_block_label(pb)
        ));
        out.push_str(&format!(
            "  \\draw[flowArrow, color=tofuPrimary] ({prev_anchor}.east) -- ({nid}.west);\n"
        ));
        prev_anchor = nid;
        cur_x += step_x;
    }

    // Output block
    let out_style = role_style(spec.output.role.as_deref().or(Some("output")));
    out.push_str(&format!(
        "  \\node[{out_style}, text width={text_w:.2}cm] (arch_out) at ({cur_x:.2}, 0) {{{}}};\n",
        format_block_label(&spec.output)
    ));
    out.push_str(&format!(
        "  \\draw[flowArrow, color=tofuPrimary] ({prev_anchor}.east) -- (arch_out.west);\n"
    ));

    // Optional overhead residual skip connection from input to fusion operator
    if let Some(res_lbl) = spec
        .residual_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let top_arc_y = max_y + 1.55;
        out.push_str(&format!(
            "  \\draw[skipArrow] (arch_in.north) -- (0, {top_arc_y:.2}) -- node[above=2pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary] {{{}}} ({fusion_x:.2}, {top_arc_y:.2}) -- (arch_fuse.north);\n",
            tex_escape_math_aware(res_lbl)
        ));
    }

    if spec.show_legend {
        let mid_x = cur_x * 0.5;
        let ly = min_y - 1.35;
        out.push_str(&render_diagram_legend(mid_x, ly));
    }

    out.push_str("\\end{tikzpicture}");
    out
}

// ── 6b. Qualitative Side-by-Side Case Study / Error Analysis Box ─────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualitativeCaseSpec {
    pub prompt_header: String,
    pub prompt_body: String,
    pub baseline_title: String,
    pub baseline_body: String,
    pub baseline_verdict: String,
    pub ours_title: String,
    pub ours_body: String,
    pub ours_verdict: String,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a publication-grade side-by-side qualitative case study / error analysis box
/// (14.8% of body figures across 30 real 2023–2026 CCF-A Best/Oral papers) using pure TikZ
/// (zero `tcolorbox` dependency, guaranteed clean compilation in every venue template).
pub fn render_qualitative_case_tex(spec: &QualitativeCaseSpec) -> String {
    let total_w = spec.width_cm.unwrap_or(14.8);
    let col_w = (total_w - 0.50) * 0.5;
    let inner_w = total_w - 0.60;
    let col_inner_w = col_w - 0.55;

    format!(
        "\\begin{{tikzpicture}}[font=\\sffamily\\footnotesize]\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintGray, draw=tofuBorder, line width=0.75pt, text width={inner_w:.2}cm, align=left, inner sep=7pt] (qprompt) at (0, 0) {{\\textbf{{\\color{{tofuInk}}{}:}} {}}};\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintCoral!45, draw=tofuAccent!70, line width=0.8pt, text width={col_inner_w:.2}cm, align=left, inner sep=7pt, anchor=north west] (qbase) at ([yshift=-0.32cm]qprompt.south west) {{\\textbf{{\\color{{tofuAccent}}{}}}\\\\[3pt]{}\\\\[4pt]{{\\scriptsize\\bfseries\\color{{tofuLoss}}{}}}}};\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintBlue!50, draw=tofuPrimary!80, line width=0.85pt, text width={col_inner_w:.2}cm, align=left, inner sep=7pt, anchor=north east] (qours) at ([yshift=-0.32cm]qprompt.south east) {{\\textbf{{\\color{{tofuPrimary}}{}}}\\\\[3pt]{}\\\\[4pt]{{\\scriptsize\\bfseries\\color{{tofuGain}}{}}}}};\n\
         \\end{{tikzpicture}}",
        tex_escape_math_aware(&spec.prompt_header),
        tex_escape_math_aware(&spec.prompt_body),
        tex_escape_math_aware(&spec.baseline_title),
        tex_escape_math_aware(&spec.baseline_body),
        tex_escape_math_aware(&spec.baseline_verdict),
        tex_escape_math_aware(&spec.ours_title),
        tex_escape_math_aware(&spec.ours_body),
        tex_escape_math_aware(&spec.ours_verdict),
    )
}

// ── 6c. Composite Multi-Panel Best-Paper Figure (Any 2 Archetypes Side-by-Side) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompositePanelSpec {
    pub subcaption: String,
    pub spec: Value,
    #[serde(default)]
    pub width_fraction: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompositeFigureSpec {
    pub panels: Vec<CompositePanelSpec>,
}

/// Compose 2 sub-figures (e.g., `(a) Paradigm Contrast` + `(b) Headline Scaling Curve`)
/// side-by-side inside a single clean `tikzpicture` with balanced visual alignment and
/// `(a)` / `(b)` sublabels (the dominant 2024–2026 CCF-A Best Paper Figure 1 idiom).
pub fn render_composite_tex(spec: &CompositeFigureSpec) -> Result<String, String> {
    if spec.panels.len() < 2 {
        return Err("composite figure requires at least 2 panels".to_string());
    }
    let left_tex = render_figure_spec_json(&spec.panels[0].spec)?;
    let right_tex = render_figure_spec_json(&spec.panels[1].spec)?;
    let lw = spec.panels[0]
        .width_fraction
        .unwrap_or(0.50)
        .clamp(0.28, 0.68);
    let rw = spec.panels[1]
        .width_fraction
        .unwrap_or((0.96 - lw).clamp(0.28, 0.68));
    let lcap = tex_escape_math_aware(&spec.panels[0].subcaption);
    let rcap = tex_escape_math_aware(&spec.panels[1].subcaption);
    Ok(format!(
        "\\begin{{minipage}}[b]{{{lw:.2}\\linewidth}}\n\
         \\centering\n\
         \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
         {left_tex}\n\
         \\end{{adjustbox}}\\\\[4pt]\n\
         {{\\footnotesize\\textbf{{(a)}} {lcap}}}\n\
         \\end{{minipage}}\\hspace{{0.03\\linewidth}}\n\
         \\begin{{minipage}}[b]{{{rw:.2}\\linewidth}}\n\
         \\centering\n\
         \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
         {right_tex}\n\
         \\end{{adjustbox}}\\\\[4pt]\n\
         {{\\footnotesize\\textbf{{(b)}} {rcap}}}\n\
         \\end{{minipage}}"
    ))
}

// ── 6d. Deterministic Algorithm Pseudocode & Takeaway Callout Box ────────

#[derive(Debug, Clone, Serialize)]
pub struct AlgorithmStep {
    /// Step kind: `stmt` | `for` | `endfor` | `if` | `elif` | `else` | `endif` | `while` | `endwhile` | `return`
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub comment: Option<String>,
}

impl<'de> Deserialize<'de> for AlgorithmStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::String(s) => Ok(Self {
                kind: "stmt".to_string(),
                text: s,
                comment: None,
            }),
            Value::Object(map) => {
                let kind = map
                    .get("kind")
                    .or_else(|| map.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("stmt")
                    .to_string();
                let text = map
                    .get("text")
                    .or_else(|| map.get("code"))
                    .or_else(|| map.get("stmt"))
                    .or_else(|| map.get("body"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let comment = map
                    .get("comment")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Ok(Self {
                    kind,
                    text,
                    comment,
                })
            }
            _ => Err(serde::de::Error::custom(
                "AlgorithmStep expects string or {kind?, text, comment?}",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlgorithmSpec {
    #[serde(
        default = "default_alg_title",
        alias = "caption",
        alias = "name",
        alias = "algorithm_name",
        alias = "heading",
        alias = "header"
    )]
    pub title: String,
    #[serde(default = "default_alg_label")]
    pub label: String,
    #[serde(
        default,
        alias = "input",
        alias = "require",
        deserialize_with = "de_string_or_vec"
    )]
    pub inputs: Vec<String>,
    #[serde(
        default,
        alias = "output",
        alias = "ensure",
        deserialize_with = "de_string_or_vec"
    )]
    pub outputs: Vec<String>,
    #[serde(alias = "lines", alias = "body")]
    pub steps: Vec<AlgorithmStep>,
    #[serde(default)]
    pub complexity: Option<String>,
}

fn default_alg_title() -> String {
    "Algorithm".to_string()
}

fn default_alg_label() -> String {
    "alg:method".to_string()
}

/// Render a guaranteed-compiling, balanced `algorithm` + `algorithmic` pseudocode block
/// with math-aware expressions, muted inline comments, and automatic closing of any
/// accidentally unclosed control blocks (bulletproof for weak models!).
pub fn render_algorithm_tex(spec: &AlgorithmSpec) -> String {
    let mut lines = Vec::new();
    lines.push("\\begin{algorithm}[t]".to_string());
    lines.push(format!(
        "\\caption{{{}}}",
        tex_escape_math_aware(&spec.title)
    ));
    lines.push(format!("\\label{{{}}}", spec.label.trim()));
    lines.push("\\small".to_string());
    lines.push(
        "\\renewcommand{\\algorithmiccomment}[1]{\\hfill {\\scriptsize\\color{tofuMuted}// #1}}"
            .to_string(),
    );
    lines.push("\\begin{algorithmic}[1]".to_string());
    if !spec.inputs.is_empty() {
        let ins: Vec<String> = spec
            .inputs
            .iter()
            .map(|s| tex_escape_math_aware(s))
            .collect();
        lines.push(format!("\\REQUIRE {}", ins.join("; ")));
    }
    if !spec.outputs.is_empty() {
        let outs: Vec<String> = spec
            .outputs
            .iter()
            .map(|s| tex_escape_math_aware(s))
            .collect();
        lines.push(format!("\\ENSURE {}", outs.join("; ")));
    }

    let mut stack: Vec<&'static str> = Vec::new();
    for step in &spec.steps {
        let body = tex_escape_math_aware(&step.text);
        let raw_comment = step
            .comment
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(tex_escape_math_aware);
        let stmt_comment = raw_comment
            .as_ref()
            .map(|c| format!(" \\COMMENT{{{c}}}"))
            .unwrap_or_default();
        let ctrl_comment = raw_comment
            .as_ref()
            .map(|c| format!("[{c}]"))
            .unwrap_or_default();
        match step.kind.trim().to_lowercase().as_str() {
            "for" => {
                lines.push(format!("\\FOR{ctrl_comment}{{{body}}}"));
                stack.push("\\ENDFOR");
            }
            "endfor" => {
                if stack.last() == Some(&"\\ENDFOR") {
                    stack.pop();
                    lines.push("\\ENDFOR".to_string());
                }
            }
            "while" => {
                lines.push(format!("\\WHILE{ctrl_comment}{{{body}}}"));
                stack.push("\\ENDWHILE");
            }
            "endwhile" => {
                if stack.last() == Some(&"\\ENDWHILE") {
                    stack.pop();
                    lines.push("\\ENDWHILE".to_string());
                }
            }
            "if" => {
                lines.push(format!("\\IF{ctrl_comment}{{{body}}}"));
                stack.push("\\ENDIF");
            }
            "elif" | "elsif" | "elseif" => {
                if stack.last() == Some(&"\\ENDIF") {
                    lines.push(format!("\\ELSIF{ctrl_comment}{{{body}}}"));
                } else {
                    lines.push(format!("\\STATE {body}{stmt_comment}"));
                }
            }
            "else" => {
                if stack.last() == Some(&"\\ENDIF") {
                    lines.push("\\ELSE".to_string());
                }
            }
            "endif" => {
                if stack.last() == Some(&"\\ENDIF") {
                    stack.pop();
                    lines.push("\\ENDIF".to_string());
                }
            }
            "return" => {
                lines.push(format!("\\RETURN {body}{stmt_comment}"));
            }
            _ => {
                lines.push(format!("\\STATE {body}{stmt_comment}"));
            }
        }
    }
    // Auto-close any unclosed FOR / WHILE / IF blocks so compilation NEVER fails.
    while let Some(closer) = stack.pop() {
        lines.push(closer.to_string());
    }
    if let Some(comp) = spec
        .complexity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "\\STATE \\textit{{Complexity:}} {}",
            tex_escape_math_aware(comp)
        ));
    }
    lines.push("\\end{algorithmic}".to_string());
    lines.push("\\end{algorithm}".to_string());
    lines.join("\n")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeawayBoxSpec {
    pub title: String,
    pub body: String,
    /// Accent style: `insight` (cobalt) | `finding` (teal) | `warning` (terracotta)
    #[serde(default)]
    pub tone: Option<String>,
}

/// Render a crisp, left-accented pure-TikZ CCF-A Key Insight / Empirical Takeaway callout
/// box (zero `tcolorbox` dependency — works inside every conference style file).
pub fn render_takeaway_box_tex(spec: &TakeawayBoxSpec) -> String {
    let (accent, tint) = match spec.tone.as_deref().map(str::trim) {
        Some("finding" | "teal" | "green") => ("tofuTeal", "tofuTintTeal"),
        Some("warning" | "caution" | "coral") => ("tofuAccent", "tofuTintCoral"),
        _ => ("tofuPrimary", "tofuTintBlue"),
    };
    format!(
        "\\par\\vspace{{4pt}}\\noindent\n\
         \\begin{{tikzpicture}}\n\
           \\node[rectangle, rounded corners=2pt, fill={tint}!75, draw=tofuBorder!60, line width=0.5pt, inner xsep=9pt, inner ysep=6pt, text width=\\dimexpr\\linewidth-20pt\\relax, align=left, font=\\small] (tbox) {{\\textbf{{\\color{{{accent}}}{}:}} {}}};\n\
           \\fill[{accent}] (tbox.north west) rectangle ([xshift=2.6pt]tbox.south west);\n\
         \\end{{tikzpicture}}\\par\\vspace{{4pt}}\n",
        tex_escape_math_aware(&spec.title),
        tex_escape_math_aware(&spec.body)
    )
}

// ── 7. Publication-Grade `booktabs` LaTeX Table Engine ───────────────────

#[derive(Debug, Clone, Serialize)]
pub struct TableColumn {
    pub name: String,
    /// `Some(true)` -> `$\uparrow$`, `Some(false)` -> `$\downarrow$`, `None` -> no arrow.
    #[serde(default)]
    pub higher_is_better: Option<bool>,
    #[serde(default)]
    pub decimals: Option<usize>,
}

impl<'de> Deserialize<'de> for TableColumn {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::String(s) => Ok(Self {
                name: s,
                higher_is_better: None,
                decimals: None,
            }),
            Value::Object(map) => {
                let name = map
                    .get("name")
                    .or_else(|| map.get("label"))
                    .or_else(|| map.get("title"))
                    .or_else(|| map.get("header"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| serde::de::Error::custom("TableColumn missing `name`"))?
                    .to_string();
                let higher_is_better = map
                    .get("higher_is_better")
                    .and_then(Value::as_bool)
                    .or_else(|| {
                        map.get("direction").and_then(Value::as_str).and_then(|d| {
                            match d.trim().to_lowercase().as_str() {
                                "up" | "higher" | "max" => Some(true),
                                "down" | "lower" | "min" => Some(false),
                                _ => None,
                            }
                        })
                    });
                let decimals = map
                    .get("decimals")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                Ok(Self {
                    name,
                    higher_is_better,
                    decimals,
                })
            }
            _ => Err(serde::de::Error::custom(
                "TableColumn expects string or {name, higher_is_better?, decimals?}",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnGroup {
    #[serde(alias = "name", alias = "label")]
    pub title: String,
    pub span: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum TableCell {
    Metric {
        value: f64,
        #[serde(default)]
        std: Option<f64>,
        #[serde(default)]
        delta: Option<f64>,
    },
    Number(f64),
    Text(String),
}

fn parse_lenient_f64(v: &Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    if let Some(s) = v.as_str() {
        let cleaned = s
            .trim()
            .trim_start_matches(['±', '+'])
            .trim_end_matches(['%', 'x', '×', 's'])
            .trim();
        if let Ok(f) = cleaned.parse::<f64>() {
            return Some(f);
        }
    }
    None
}

impl<'de> Deserialize<'de> for TableCell {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::Null => Ok(Self::Text("—".to_string())),
            Value::Number(n) => Ok(Self::Number(n.as_f64().unwrap_or(0.0))),
            Value::String(s) => Ok(Self::Text(s)),
            Value::Object(map) => {
                if let Some(val_v) = map
                    .get("value")
                    .or_else(|| map.get("val"))
                    .or_else(|| map.get("mean"))
                    .or_else(|| map.get("score"))
                    .or_else(|| map.get("y"))
                {
                    if let Some(value) = parse_lenient_f64(val_v) {
                        let std = map
                            .get("std")
                            .or_else(|| map.get("err"))
                            .or_else(|| map.get("se"))
                            .and_then(parse_lenient_f64);
                        let delta = map
                            .get("delta")
                            .or_else(|| map.get("diff"))
                            .or_else(|| map.get("gain"))
                            .and_then(parse_lenient_f64);
                        return Ok(Self::Metric { value, std, delta });
                    }
                    if let Some(s) = val_v.as_str() {
                        return Ok(Self::Text(s.to_string()));
                    }
                }
                if let Some(txt) = map
                    .get("text")
                    .or_else(|| map.get("label"))
                    .and_then(Value::as_str)
                {
                    return Ok(Self::Text(txt.to_string()));
                }
                Err(serde::de::Error::custom(
                    "TableCell expects number, string, or {value, std?, delta?}",
                ))
            }
            _ => Err(serde::de::Error::custom(
                "TableCell expects number, string, or {value, std?, delta?}",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableRow {
    #[serde(alias = "name", alias = "label", alias = "model")]
    pub method: String,
    #[serde(default, alias = "cite")]
    pub citation: Option<String>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub is_oracle: bool,
    #[serde(default)]
    pub rule_before: bool,
    #[serde(default)]
    pub group_header: Option<String>,
    #[serde(alias = "values", alias = "metrics")]
    pub cells: Vec<TableCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSpec {
    #[serde(alias = "title")]
    pub caption: String,
    #[serde(default = "default_table_label")]
    pub label: String,
    #[serde(default)]
    pub wide: bool,
    #[serde(default)]
    pub column_groups: Vec<ColumnGroup>,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<TableRow>,
}

fn default_table_label() -> String {
    "tab:main".to_string()
}

/// Render a publication-grade CCF-A `booktabs` table:
/// - Zero vertical lines, crisp `\toprule`/`\cmidrule(lr)`/`\midrule`/`\bottomrule`
/// - Automatic bold-best (`\textbf{}`) & underline-second (`\underline{}`) per column
///   (excluding oracle reference rows)
/// - Compact `$\pm$` uncertainty & optional colored delta tags
/// - Zero-overhang `\rowcolor{tofuTintBlue}[0pt][0pt]` highlight on `Ours` rows
/// - Shrink-only `\begin{adjustbox}{max width=\linewidth}` wrapper (NEVER scales small
///   tables UP to oversized fonts, and NEVER overflows column/text margins!)
pub fn render_booktabs_table_tex(spec: &TableSpec) -> String {
    let n_cols = spec.columns.len();
    if n_cols == 0 || spec.rows.is_empty() {
        return String::new();
    }

    // Determine effective optimization direction per column: explicit `higher_is_better`,
    // or declared in the column name / enclosing column group header (`higher is better` / `↑` vs `lower is better` / `↓`).
    let mut group_title_for_col: Vec<&str> = vec![""; n_cols];
    {
        let mut cur = 0usize;
        for g in &spec.column_groups {
            for slot in group_title_for_col.iter_mut().skip(cur).take(g.span) {
                *slot = g.title.as_str();
            }
            cur += g.span;
        }
    }
    let infer_direction = |col: &TableColumn, grp: &str| -> Option<bool> {
        if col.higher_is_better.is_some() {
            return col.higher_is_better;
        }
        let combined = format!("{} {}", col.name.to_lowercase(), grp.to_lowercase());
        if combined.contains("higher is better")
            || combined.contains('↑')
            || combined.contains("\\uparrow")
        {
            Some(true)
        } else if combined.contains("lower is better")
            || combined.contains('↓')
            || combined.contains("\\downarrow")
        {
            Some(false)
        } else {
            None
        }
    };

    // Determine best & second-best numeric values per column (excluding oracle rows).
    let mut best_second: Vec<Option<(f64, Option<f64>)>> = Vec::with_capacity(n_cols);
    for (cidx, col) in spec.columns.iter().enumerate() {
        let Some(higher) = infer_direction(col, group_title_for_col[cidx]) else {
            best_second.push(None);
            continue;
        };
        let mut vals: Vec<f64> = spec
            .rows
            .iter()
            .filter(|r| !r.is_oracle)
            .filter_map(|r| r.cells.get(cidx))
            .filter_map(|cell| match cell {
                TableCell::Metric { value, .. } if value.is_finite() => Some(*value),
                TableCell::Number(v) if v.is_finite() => Some(*v),
                _ => None,
            })
            .collect();
        if higher {
            vals.sort_by(|a, b| b.total_cmp(a));
        } else {
            vals.sort_by(|a, b| a.total_cmp(b));
        }
        vals.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
        let best = vals.first().copied();
        let second = vals.get(1).copied();
        best_second.push(best.map(|b| (b, second)));
    }

    let env = if spec.wide { "table*" } else { "table" };
    // Use standard `\tabcolsep` outer margins (`lccc`) with standard `\rowcolor{...}`:
    // gives 100% solid continuous row tinting across ALL columns with ZERO white inter-column gaps
    // AND terminates flush with `\toprule`/`\bottomrule` (zero overhang!).
    let col_spec = format!("l{}", "c".repeat(n_cols));
    let mut lines = Vec::new();
    lines.push(format!("\\begin{{{env}}}[t]"));
    lines.push("\\centering".to_string());
    lines.push("\\small".to_string());
    lines.push("\\setlength{\\tabcolsep}{5.5pt}".to_string());
    lines.push(format!("\\caption{{{}}}", spec.caption.trim()));
    lines.push(format!("\\label{{{}}}", spec.label.trim()));
    lines.push("\\begin{adjustbox}{max width=\\linewidth}".to_string());
    lines.push(format!("\\begin{{tabular}}{{{col_spec}}}"));
    lines.push("\\toprule".to_string());

    if !spec.column_groups.is_empty() {
        let mut grp_cells = vec![String::new()];
        let mut cmids = Vec::new();
        let mut cursor = 2usize;
        for g in &spec.column_groups {
            let end = cursor + g.span.saturating_sub(1);
            grp_cells.push(format!(
                "\\multicolumn{{{}}}{{c}}{{\\textbf{{{}}}}}",
                g.span,
                tex_escape_math_aware(&g.title)
            ));
            cmids.push(format!("\\cmidrule(lr){{{cursor}-{end}}}"));
            cursor = end + 1;
        }
        lines.push(format!("{} \\\\", grp_cells.join(" & ")));
        lines.push(cmids.join(" "));
    }

    let mut hdr_cells = vec!["\\textbf{Method}".to_string()];
    for col in &spec.columns {
        let arrow = match col.higher_is_better {
            Some(true) => " $\\uparrow$",
            Some(false) => " $\\downarrow$",
            None => "",
        };
        hdr_cells.push(format!(
            "\\textbf{{{}}}{arrow}",
            tex_escape_math_aware(&col.name)
        ));
    }
    lines.push(format!("{} \\\\", hdr_cells.join(" & ")));
    lines.push("\\midrule".to_string());

    for row in &spec.rows {
        if let Some(gh) = row
            .group_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push("\\midrule".to_string());
            lines.push(format!(
                "\\multicolumn{{{}}}{{l}}{{\\textit{{\\color{{tofuMuted}}{}}}}} \\\\",
                n_cols + 1,
                tex_escape_math_aware(gh)
            ));
        } else if row.rule_before {
            lines.push("\\midrule".to_string());
        }
        let mut row_prefix = String::new();
        if row.is_ours {
            row_prefix.push_str("\\rowcolor{tofuTintBlue} ");
        } else if row.is_oracle {
            row_prefix.push_str("\\rowcolor{tofuTintGray} ");
        }
        let method_text = if row.is_ours {
            format!("\\textbf{{{}}}", tex_escape_math_aware(&row.method))
        } else if row.is_oracle {
            format!(
                "\\textit{{\\color{{tofuMuted}}{}}}",
                tex_escape_math_aware(&row.method)
            )
        } else {
            tex_escape_math_aware(&row.method)
        };
        let method_cell = match row
            .citation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // Only emit `\citep{...}` for real BibTeX key tokens (no spaces); render prose notes
            // like `"dense baseline"` safely as muted parenthetical text so BibTeX never errors!
            Some(cite) if !cite.chars().any(char::is_whitespace) => {
                format!("{method_text} \\citep{{{cite}}}")
            }
            Some(note) => format!(
                "{method_text} {{\\scriptsize\\color{{tofuMuted}}({})}}",
                tex_escape_math_aware(note)
            ),
            None => method_text,
        };
        let mut cells_out = vec![format!("{row_prefix}{method_cell}")];
        for (cidx, col) in spec.columns.iter().enumerate() {
            let dec = col.decimals.unwrap_or(2);
            let rank = if row.is_oracle {
                None
            } else {
                best_second[cidx]
            };
            let formatted = match row.cells.get(cidx) {
                Some(TableCell::Text(s)) => {
                    let esc = tex_escape_math_aware(s);
                    if row.is_oracle {
                        format!("\\textcolor{{tofuMuted}}{{{esc}}}")
                    } else {
                        esc
                    }
                }
                Some(TableCell::Number(v)) => {
                    let s = format_ranked_cell(*v, None, None, dec, rank, col.higher_is_better);
                    if row.is_oracle {
                        format!("\\textcolor{{tofuMuted}}{{{s}}}")
                    } else {
                        s
                    }
                }
                Some(TableCell::Metric { value, std, delta }) => {
                    let s =
                        format_ranked_cell(*value, *std, *delta, dec, rank, col.higher_is_better);
                    if row.is_oracle {
                        format!("\\textcolor{{tofuMuted}}{{{s}}}")
                    } else {
                        s
                    }
                }
                None => "--".to_string(),
            };
            cells_out.push(formatted);
        }
        lines.push(format!("{} \\\\", cells_out.join(" & ")));
    }

    lines.push("\\bottomrule".to_string());
    lines.push("\\end{tabular}".to_string());
    lines.push("\\end{adjustbox}".to_string());
    lines.push(format!("\\end{{{env}}}"));
    lines.join("\n")
}

fn format_ranked_cell(
    value: f64,
    std: Option<f64>,
    delta: Option<f64>,
    decimals: usize,
    rank: Option<(f64, Option<f64>)>,
    higher_is_better: Option<bool>,
) -> String {
    if !value.is_finite() {
        return "--".to_string();
    }
    let val_str = format!("{value:.decimals$}");
    let styled = match rank {
        Some((best, _)) if (value - best).abs() < 1e-9 => format!("\\textbf{{{val_str}}}"),
        Some((_, Some(sec))) if (value - sec).abs() < 1e-9 => format!("\\underline{{{val_str}}}"),
        _ => val_str,
    };
    let mut out = styled;
    if let Some(s) = std.filter(|v| v.is_finite() && *v >= 0.0) {
        out.push_str(&format!(
            "{{\\scriptsize\\color{{tofuMuted}}$\\pm${s:.decimals$}}}"
        ));
    }
    if let Some(d) = delta.filter(|v| v.is_finite() && v.abs() > 1e-9) {
        let good = match higher_is_better {
            Some(false) => d < 0.0,
            _ => d > 0.0,
        };
        let col = if good { "tofuGain" } else { "tofuLoss" };
        let sign = if d > 0.0 { "+" } else { "" };
        out.push_str(&format!(
            " {{\\scriptsize\\color{{{col}}}({sign}{d:.decimals$})}}"
        ));
    }
    out
}

// ── 8. Smart CSV Auto-Figure Generator ───────────────────────────────────

/// Parse a flexible results CSV into a publication-grade multi-series pgfplots chart.
/// Supports:
/// - `series,x,y[,err]` -> multi-series line chart with optional shaded CI bands!
/// - `method,score[,err]` (2-3 cols where col 1 is non-numeric category, col 2 numeric) -> bar chart!
pub fn render_csv_auto_figure(csv_text: &str, xlabel: &str, ylabel: &str) -> Option<String> {
    let raw_lines: Vec<&str> = csv_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if raw_lines.len() < 2 {
        return None;
    }

    let first_parts: Vec<&str> = raw_lines[0].split(',').map(str::trim).collect();
    let has_header = first_parts.len() >= 2 && first_parts[1].parse::<f64>().is_err();
    let data_lines = if has_header {
        &raw_lines[1..]
    } else {
        &raw_lines[..]
    };
    let inferred_x = if has_header && first_parts.len() >= 3 && !first_parts[1].is_empty() {
        first_parts[1]
    } else {
        xlabel
    };
    let inferred_y = if has_header && first_parts.len() >= 3 && !first_parts[2].is_empty() {
        first_parts[2]
    } else if has_header && first_parts.len() == 2 && !first_parts[1].is_empty() {
        first_parts[1]
    } else {
        ylabel
    };

    let mut series_map: BTreeMap<String, Vec<LinePoint>> = BTreeMap::new();
    let mut series_order: Vec<String> = Vec::new();
    for line in data_lines {
        let p: Vec<&str> = line.split(',').map(str::trim).collect();
        if p.len() >= 3 {
            if let (Ok(x), Ok(y)) = (p[1].parse::<f64>(), p[2].parse::<f64>()) {
                if x.is_finite() && y.is_finite() {
                    let err = p
                        .get(3)
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|e| e.is_finite() && *e >= 0.0);
                    let name = p[0].to_string();
                    if !series_map.contains_key(&name) {
                        series_order.push(name.clone());
                    }
                    series_map
                        .entry(name)
                        .or_default()
                        .push(LinePoint { x, y, err });
                }
            }
        }
    }
    let total_line_pts: usize = series_map.values().map(Vec::len).sum();
    let multi_x = series_map.values().any(|pts| pts.len() >= 2);
    if total_line_pts >= 2 && multi_x {
        let series: Vec<LineSeries> = series_order
            .into_iter()
            .filter_map(|name| {
                let points = series_map.remove(&name)?;
                let lc = name.to_lowercase();
                let is_ours = lc.contains("ours") || lc.contains("proposed");
                Some(LineSeries {
                    name,
                    points,
                    is_ours,
                    dashed: false,
                })
            })
            .collect();
        return Some(render_line_chart_tex(&LineChartSpec {
            xlabel: inferred_x.to_string(),
            ylabel: inferred_y.to_string(),
            title: None,
            log_x: false,
            reference_line: None,
            vertical_marker: None,
            annotations: Vec::new(),
            series,
            width_cm: None,
            height_cm: None,
            palette: None,
        }));
    }

    let mut cats = Vec::new();
    let mut vals = Vec::new();
    for line in data_lines {
        let p: Vec<&str> = line.split(',').map(str::trim).collect();
        if p.len() >= 2 {
            if let Ok(y) = p[1].parse::<f64>() {
                if y.is_finite() {
                    let err = p
                        .get(2)
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|e| e.is_finite() && *e >= 0.0);
                    cats.push(p[0].to_string());
                    vals.push(BarDatum { y, err });
                }
            }
        }
    }
    if cats.len() >= 2 {
        return Some(render_bar_chart_tex(&BarChartSpec {
            categories: cats,
            ylabel: inferred_y.to_string(),
            title: None,
            ymin: Some(0.0),
            reference_line: None,
            series: vec![BarSeries {
                name: inferred_y.to_string(),
                values: vals,
                is_ours: true,
            }],
            show_values: true,
            horizontal: false,
            width_cm: None,
            height_cm: None,
            palette: None,
        }));
    }
    None
}

/// Supported figure archetype kinds accepted by `render_figure_spec_json`.
pub const FIGURE_KINDS: &[&str] = &[
    "line",
    "bar",
    "stacked_bar",
    "pareto",
    "multipanel",
    "heatmap",
    "radar",
    "paradigm_contrast",
    "staged_pipeline",
    "architecture_flow",
    "qualitative_case",
    "composite",
];

/// Compact 1-line JSON template for each figure archetype (returned in tool errors
/// and docs so even weak/fast models nail the exact schema in 1 shot!).
pub fn figure_spec_template(kind: &str) -> &'static str {
    match kind {
        "line" | "scaling" | "curve" => {
            r#"{"kind":"line","xlabel":"Context (K)","ylabel":"Acc (%)","log_x":true,"reference_line":["Full-KV",84.8],"series":[{"name":"Ours","is_ours":true,"points":[{"x":8,"y":84.4,"err":0.5}]}]}"#
        }
        "bar" | "ablation" => {
            r#"{"kind":"bar","categories":["Full","w/o X"],"ylabel":"Score (%)","ymin":50,"show_values":true,"reference_line":["Oracle",85.4],"series":[{"name":"32K","is_ours":true,"values":[{"y":84.2,"err":0.5},{"y":75.8,"err":0.8}]}]}"#
        }
        "stacked_bar" | "breakdown" => {
            r#"{"kind":"stacked_bar","categories":["Base","Ours"],"ylabel":"Latency (ms)","show_totals":true,"components":[{"name":"KV Load","values":[24.0,4.1]},{"name":"Attn","values":[11.5,4.3]}]}"#
        }
        "pareto" | "tradeoff" => {
            r#"{"kind":"pareto","xlabel":"Latency (ms)","ylabel":"Acc (%)","lower_cost_better":true,"higher_score_better":true,"points":[{"label":"Ours","cost":14.2,"score":82.1,"is_ours":true}]}"#
        }
        "multipanel" | "groupplot" => {
            r#"{"kind":"multipanel","panels":[{"title":"Task A","xlabel":"Budget","ylabel":"F1","series":[{"name":"Ours","is_ours":true,"points":[{"x":12.5,"y":82.1}]}]}]}"#
        }
        "heatmap" | "matrix" => {
            r#"{"kind":"heatmap","title":"Sensitivity","row_labels":["r=16","r=32"],"col_labels":["B=256","B=512"],"values":[[78.6,80.2],[82.1,82.4]],"highlight_row":1,"show_colorbar":true}"#
        }
        "radar" | "spider" => {
            r#"{"kind":"radar","axes":["QA","Code","NIAH","Speed"],"max_val":100,"series":[{"name":"Ours","is_ours":true,"values":[82,77,98,91]}]}"#
        }
        "paradigm_contrast" | "contrast" => {
            r#"{"kind":"paradigm_contrast","prior_title":"(a) Prior","prior_steps":[{"title":"Step 1","subtitle":"Detail","role":"input"},{"title":"Drop","role":"failure"}],"failure_callout":"Breaks invariant","ours_title":"(b) Ours","ours_steps":[{"title":"Step 1","role":"input"},{"title":"Fold","role":"invariant"}],"invariant_callout":"Exact guarantee"}"#
        }
        "staged_pipeline" | "pipeline" => {
            r#"{"kind":"staged_pipeline","stages":[{"stage_name":"Stage 1","blocks":[{"title":"Block A","subtitle":"$O(d)$","role":"novel"}],"edge_label":"out"}],"show_legend":true}"#
        }
        "architecture_flow" | "architecture" | "multibranch" => {
            r#"{"kind":"architecture_flow","input":{"title":"Input $X$","role":"input"},"branches":[{"name":"Branch 1","blocks":[{"title":"Op","role":"novel"}],"edge_label":"global"}],"fusion_op":"$\\oplus$","fusion_label":"Merge","output":{"title":"Output","role":"output"},"show_legend":true}"#
        }
        "qualitative_case" | "case_study" => {
            r#"{"kind":"qualitative_case","prompt_header":"Query","prompt_body":"...","baseline_title":"(a) Baseline","baseline_body":"...","baseline_verdict":"Fail","ours_title":"(b) Ours","ours_body":"...","ours_verdict":"Exact"}"#
        }
        "composite" => {
            r#"{"kind":"composite","panels":[{"subcaption":"Paradigm.","width_fraction":0.52,"spec":{"kind":"paradigm_contrast",...}},{"subcaption":"Scaling.","width_fraction":0.44,"spec":{"kind":"line",...}}]}"#
        }
        _ => {
            r#"{"kind":"paradigm_contrast|staged_pipeline|architecture_flow|composite|line|bar|stacked_bar|pareto|multipanel|heatmap|radar|qualitative_case", ...}"#
        }
    }
}

pub const TABLE_SPEC_TEMPLATE: &str = r#"{"caption":"Main results.","label":"tab:main","wide":true,"column_groups":[{"title":"Quality","span":2}],"columns":[{"name":"QA","higher_is_better":true,"decimals":1},{"name":"Latency","higher_is_better":false,"decimals":1}],"rows":[{"method":"Oracle","is_oracle":true,"cells":[84.8,41.8]},{"method":"SnapKV","citation":"li2024","rule_before":true,"cells":[{"value":63.4,"std":1.5},21.4]},{"method":"Ours","is_ours":true,"rule_before":true,"cells":[{"value":82.1,"std":0.8,"delta":18.7},14.2]}]}"#;

pub const ALGORITHM_SPEC_TEMPLATE: &str = r#"{"title":"Method Name","label":"alg:method","inputs":["Input X"],"outputs":["Output Y"],"steps":[{"kind":"for","text":"chunk $c$","comment":"$O(d)$"},{"kind":"stmt","text":"Update basis"},{"kind":"endfor","text":""},{"kind":"return","text":"$Y$"}],"complexity":"$O(dr)$"}"#;

/// Dispatch a typed JSON figure spec to its deterministic pure-vector TikZ/pgfplots renderer.
pub fn render_figure_spec_json(spec: &Value) -> Result<String, String> {
    let kind = spec["kind"]
        .as_str()
        .ok_or_else(|| "figure spec missing 'kind'".to_string())?;
    let with_hint = |e: serde_json::Error| {
        format!(
            "invalid {kind} spec: {e}. Expected template: {}",
            figure_spec_template(kind)
        )
    };
    match kind {
        "line" | "scaling" | "curve" => {
            let parsed: LineChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_line_chart_tex(&parsed))
        }
        "bar" | "ablation" => {
            let parsed: BarChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_bar_chart_tex(&parsed))
        }
        "stacked_bar" | "breakdown" => {
            let parsed: StackedBarSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_stacked_bar_tex(&parsed))
        }
        "pareto" | "tradeoff" => {
            let parsed: ParetoPlotSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_pareto_plot_tex(&parsed))
        }
        "multipanel" | "groupplot" => {
            let parsed: MultiPanelSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_multipanel_line_tex(&parsed))
        }
        "heatmap" | "matrix" => {
            let parsed: HeatmapSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_heatmap_tex(&parsed))
        }
        "radar" | "spider" => {
            let parsed: RadarChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_radar_chart_tex(&parsed))
        }
        "paradigm_contrast" | "contrast" => {
            let parsed: ParadigmContrastSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_paradigm_contrast_tex(&parsed))
        }
        "staged_pipeline" | "pipeline" => {
            let parsed: StagedPipelineSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_staged_pipeline_tex(&parsed))
        }
        "architecture_flow" | "architecture" | "multibranch" => {
            let parsed: ArchitectureFlowSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_architecture_flow_tex(&parsed))
        }
        "qualitative_case" | "case_study" => {
            let parsed: QualitativeCaseSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_qualitative_case_tex(&parsed))
        }
        "composite" => {
            let parsed: CompositeFigureSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_composite_tex(&parsed)
        }
        other => Err(format!(
            "unsupported figure kind: {other}; expected one of: {}",
            FIGURE_KINDS.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn math_aware_escape_preserves_inline_math_and_escapes_prose() {
        let s = "Rank-$r$ folding ($\\mathcal{O}(d)$) saves 87.5% KV_cache at 2.9× speed";
        let out = tex_escape_math_aware(s);
        assert!(out.contains("$r$"), "{out}");
        assert!(out.contains("$\\mathcal{O}(d)$"), "{out}");
        assert!(out.contains(r"87.5\%"), "{out}");
        assert!(out.contains(r"KV\_cache"), "{out}");
        assert!(out.contains(r"$\times$"), "{out}");

        // Lone unclosed dollar is escaped safely.
        assert_eq!(
            tex_escape_math_aware("Cost $12 per run"),
            r"Cost \$12 per run"
        );
    }

    #[test]
    fn multi_series_csv_renders_exact_coordinates_ci_bounds_and_balanced_envs() {
        let csv = "method,tokens,acc,std\nBaseline,1,68.2,1.1\nBaseline,4,71.5,0.9\nOurs,1,74.1,0.7\nOurs,4,82.4,0.5\n";
        let tex = render_csv_auto_figure(csv, "x", "y").unwrap();
        assert_eq!(tex.matches("\\begin{tikzpicture}").count(), 1);
        assert_eq!(tex.matches("\\end{tikzpicture}").count(), 1);
        assert_eq!(tex.matches("\\begin{axis}").count(), 1);
        assert_eq!(tex.matches("\\end{axis}").count(), 1);
        assert!(tex.contains("xlabel={tokens}"), "{tex}");
        assert!(tex.contains("ylabel={acc}"), "{tex}");
        // Exact central coordinates for both series
        assert!(
            tex.contains("(1,68.2)") && tex.contains("(4,71.5)"),
            "{tex}"
        );
        assert!(
            tex.contains("(1,74.1)") && tex.contains("(4,82.4)"),
            "{tex}"
        );
        // Exact CI band upper/lower envelope points (y +/- std)
        assert!(
            tex.contains("(1,69.3)") && tex.contains("(1,67.1)"),
            "{tex}"
        );
        assert!(
            tex.contains("(4,82.9)") && tex.contains("(4,81.9)"),
            "{tex}"
        );
        assert!(tex.contains("fill between"), "{tex}");
        assert!(tex.contains("\\textbf{Ours}"), "{tex}");
        assert!(tex.contains("Baseline"), "{tex}");
        assert!(tex.contains("axis x line*=bottom"), "{tex}");

        // 2-column categorical CSV falls back to bar chart with exact bar heights
        let bar_csv = "method,score,err\nDense,71.2,0.4\nSparse,78.9,0.3\n";
        let bar_tex = render_csv_auto_figure(bar_csv, "method", "score").unwrap();
        assert!(bar_tex.contains("ybar"), "{bar_tex}");
        assert!(
            bar_tex.contains("(Dense,71.2)") || bar_tex.contains("71.2"),
            "{bar_tex}"
        );
        assert!(bar_tex.contains("78.9"), "{bar_tex}");
        assert!(render_csv_auto_figure("only_one_line", "x", "y").is_none());
    }

    #[test]
    fn tex_escape_fmt_num_and_palette_invariants() {
        assert_eq!(
            tex_escape(r"100% of a_b & #1 $x^2$ ~ {k} \end"),
            r"100\% of a\_b \& \#1 \$x\textasciicircum{}2\$ \textasciitilde{} \{k\} \textbackslash{}end"
        );
        assert_eq!(fmt_num(3.500, 3), "3.5");
        assert_eq!(fmt_num(-0.0001, 2), "0");
        assert_eq!(fmt_num(42.0, 0), "42");
        assert_eq!(fmt_num(f64::NAN, 2), "0");
        assert_eq!(fmt_num(f64::INFINITY, 2), "0");

        assert_eq!(
            PalettePreset::from_name(Some("okabe-ito")),
            PalettePreset::OkabeIto
        );
        assert_eq!(
            PalettePreset::from_name(Some("colorblind")),
            PalettePreset::OkabeIto
        );
        assert_eq!(PalettePreset::from_name(None), PalettePreset::Editorial);
        let standalone = wrap_standalone_tex(
            r"\begin{tikzpicture}\end{tikzpicture}",
            PalettePreset::OkabeIto,
        );
        assert!(standalone.contains("\\definecolor{tofuPrimary}{HTML}{0072B2}"));
        assert!(standalone.contains("\\documentclass[border=5pt]{standalone}"));
    }

    #[test]
    fn booktabs_table_uses_adjustbox_zero_overhang_and_excludes_oracle_from_rank() {
        let spec = TableSpec {
            caption: "Main comparison on benchmarks.".into(),
            label: "tab:main".into(),
            wide: true,
            column_groups: vec![ColumnGroup {
                title: "Reasoning".into(),
                span: 2,
            }],
            columns: vec![
                TableColumn {
                    name: "Acc".into(),
                    higher_is_better: Some(true),
                    decimals: Some(1),
                },
                TableColumn {
                    name: "Latency (ms)".into(),
                    higher_is_better: Some(false),
                    decimals: Some(1),
                },
            ],
            rows: vec![
                TableRow {
                    method: "Oracle".into(),
                    citation: None,
                    is_ours: false,
                    is_oracle: true,
                    rule_before: false,
                    group_header: None,
                    cells: vec![TableCell::Number(95.0), TableCell::Number(50.0)],
                },
                TableRow {
                    method: "Baseline A".into(),
                    citation: Some("smith2025".into()),
                    is_ours: false,
                    is_oracle: false,
                    rule_before: true,
                    group_header: None,
                    cells: vec![
                        TableCell::Metric {
                            value: 74.2,
                            std: Some(0.4),
                            delta: None,
                        },
                        TableCell::Number(18.5),
                    ],
                },
                TableRow {
                    method: "Ours".into(),
                    citation: None,
                    is_ours: true,
                    is_oracle: false,
                    rule_before: true,
                    group_header: None,
                    cells: vec![
                        TableCell::Metric {
                            value: 81.6,
                            std: Some(0.2),
                            delta: Some(7.4),
                        },
                        TableCell::Number(11.2),
                    ],
                },
            ],
        };
        let tex = render_booktabs_table_tex(&spec);
        assert!(
            tex.contains("\\begin{adjustbox}{max width=\\linewidth}"),
            "{tex}"
        );
        assert!(!tex.contains("\\resizebox"), "{tex}");
        assert!(tex.contains("\\rowcolor{tofuTintBlue}"), "{tex}");
        assert!(
            !tex.contains("[0pt][0pt]"),
            "no white inter-column rowcolor gaps: {tex}"
        );
        assert!(tex.contains("\\textbf{81.6}"), "{tex}");
        assert!(tex.contains("\\underline{74.2}"), "{tex}");
        assert!(tex.contains("\\textbf{11.2}"), "{tex}");
        assert!(
            !tex.contains("\\textbf{95.0}"),
            "oracle must not steal bold rank: {tex}"
        );
    }

    #[test]
    fn new_ccfa_archetypes_architecture_stacked_radar_case_algorithm_takeaway_emit_valid_tex() {
        let arch = render_figure_spec_json(&json!({
            "kind": "architecture_flow",
            "input": {"title": "Input $\\mathbf{X}$", "subtitle": "$\\mathbb{R}^{L \\times d}$"},
            "branches": [
                {"name": "Compressed Path", "blocks": [{"title": "Block Pool", "role": "novel"}]},
                {"name": "Sliding Window", "blocks": [{"title": "Local Attn", "role": "frozen"}]},
                {"name": "Spectral Fold", "blocks": [{"title": "Rank-$r$ Fold", "role": "invariant"}]}
            ],
            "fusion_op": "$\\oplus$",
            "fusion_label": "Gated Merge",
            "output": {"title": "Output $\\mathbf{O}$", "role": "output"},
            "residual_label": "Skip connection",
            "show_legend": true
        }))
        .unwrap();
        assert!(
            arch.contains("opNode") && arch.contains("$\\oplus$"),
            "{arch}"
        );

        let stacked = render_figure_spec_json(&json!({
            "kind": "stacked_bar",
            "categories": ["Full-KV", "SnapKV", "SpecFold"],
            "ylabel": "Latency (ms)",
            "components": [
                {"name": "KV Load", "values": [24.0, 9.2, 4.1]},
                {"name": "Attention", "values": [11.5, 6.4, 4.3]},
                {"name": "FFN", "values": [6.3, 5.8, 5.8]}
            ],
            "show_totals": true
        }))
        .unwrap();
        assert!(stacked.contains("ybar stacked"), "{stacked}");

        let radar = render_figure_spec_json(&json!({
            "kind": "radar",
            "axes": ["QA", "Code", "NIAH", "Math", "Speed"],
            "series": [
                {"name": "Ours", "values": [82.1, 76.9, 97.6, 80.5, 92.0], "is_ours": true},
                {"name": "SnapKV", "values": [63.4, 65.2, 79.4, 68.0, 62.0]}
            ]
        }))
        .unwrap();
        assert!(radar.contains("\\filldraw"), "{radar}");

        let qcase = render_figure_spec_json(&json!({
            "kind": "qualitative_case",
            "prompt_header": "128K Multi-Hop Query",
            "prompt_body": "Which treaty clause governed port tariffs in 1894?",
            "baseline_title": "(a) SnapKV (Hard Eviction)",
            "baseline_body": "Evicted mid-document bridge tokens; hallucinated clause 4.",
            "baseline_verdict": "Incorrect: bridge key evicted at step 48K",
            "ours_title": "(b) SpecFold (Ours)",
            "ours_body": "Retained Gram subspace for bridge keys; retrieved clause 9b verbatim.",
            "ours_verdict": "Exact match (12.5% KV budget)"
        }))
        .unwrap();
        assert!(
            qcase.contains("tofuTintCoral") && qcase.contains("tofuTintBlue"),
            "{qcase}"
        );

        let algo = render_algorithm_tex(&AlgorithmSpec {
            title: "Streaming Spectral Folding".into(),
            label: "alg:fold".into(),
            inputs: vec!["Key-value chunk $(\\mathbf{K}_e, \\mathbf{V}_e)$".into()],
            outputs: vec![
                "Folded basis $(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$".into(),
            ],
            steps: vec![
                AlgorithmStep {
                    kind: "for".into(),
                    text: "chunk $c = 1, \\dots, T/B$".into(),
                    comment: Some("$\\mathcal{O}(B d r)$".into()),
                },
                AlgorithmStep {
                    kind: "stmt".into(),
                    text: "Update rank-$r$ subspace $\\mathbf{Q}_r$".into(),
                    comment: None,
                },
                // Intentionally omit endfor to verify auto-closure!
                AlgorithmStep {
                    kind: "return".into(),
                    text: "$(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$".into(),
                    comment: None,
                },
            ],
            complexity: Some("$\\mathcal{O}(d r)$ per token".into()),
        });
        assert!(
            (algo.contains("\\FOR{") || algo.contains("\\FOR[")) && algo.contains("\\ENDFOR"),
            "{algo}"
        );

        let box_tex = render_takeaway_box_tex(&TakeawayBoxSpec {
            title: "Key Finding 1".into(),
            body: "Preserving $\\mathbf{K}_e^\\top \\mathbf{V}_e$ eliminates 96% of long-context logit drift.".into(),
            tone: Some("finding".into()),
        });
        assert!(
            box_tex.contains("tofuTeal") && box_tex.contains(r"96\%"),
            "{box_tex}"
        );
    }

    #[test]
    fn wcag_heatmap_contrast_switches_cleanly_at_high_tint() {
        assert_eq!(
            heatmap_text_color(PalettePreset::Editorial, 35.0),
            "tofuInk"
        );
        assert_eq!(
            heatmap_text_color(PalettePreset::Editorial, 58.0),
            "tofuInk"
        );
        assert_eq!(heatmap_text_color(PalettePreset::Editorial, 82.0), "white");
    }

    #[test]
    fn forgiving_serde_accepts_natural_weak_model_shorthand() {
        // Bare numbers in BarDatum + object reference_line
        let bar = render_figure_spec_json(&json!({
            "kind": "bar",
            "categories": ["Full", "Ablated"],
            "ylabel": "Acc (%)",
            "reference_line": {"label": "Oracle", "y": 85.4},
            "series": [{"name": "32K", "values": [84.2, 75.8]}]
        }))
        .unwrap();
        assert!(bar.contains("Oracle") && bar.contains("84.2"), "{bar}");

        // Bare strings in DiagramBlock + omitted callouts
        let pc = render_figure_spec_json(&json!({
            "kind": "paradigm_contrast",
            "prior_title": "(a) Prior",
            "prior_steps": ["Stream", "Drop"],
            "ours_title": "(b) Ours",
            "ours_steps": ["Stream", "Fold"]
        }))
        .unwrap();
        assert!(pc.contains("Stream") && pc.contains("Fold"), "{pc}");

        // Reversed [y, label] reference_line + tuple points in LineChart
        let ln = render_figure_spec_json(&json!({
            "kind": "line",
            "xlabel": "Ctx",
            "ylabel": "Acc",
            "reference_line": [84.8, "Full-KV"],
            "series": [{"name": "Ours", "points": [[8, 84.4, 0.5], [128, 82.1, 0.8]]}]
        }))
        .unwrap();
        assert!(ln.contains("Full-KV") && ln.contains("82.1"), "{ln}");

        // Bare string TableColumn + TableRow `name`/`values` aliases
        let tab: TableSpec = serde_json::from_value(json!({
            "title": "Summary.",
            "columns": ["QA", {"header": "Lat", "direction": "lower"}],
            "rows": [{"name": "Ours", "is_ours": true, "values": [82.1, 14.2]}]
        }))
        .unwrap();
        assert!(render_booktabs_table_tex(&tab).contains("\\textbf{Ours}"));

        // Live LaTeX cross-references and formatting macros inside takeaway boxes must stay live!
        assert_eq!(
            tex_escape_math_aware(r"See Theorem~\ref{thm:bound} and \textsc{SpecFold} (96.8%)."),
            r"See Theorem~\ref{thm:bound} and \textsc{SpecFold} (96.8\%)."
        );

        // Already-escaped `\%`, `\&`, `\_` in JSON labels must NOT double-escape to `\textbackslash{}\%`!
        assert_eq!(
            tex_escape_math_aware(r"Quality (\%, higher is better) & R\&D"),
            r"Quality (\%, higher is better) \& R\&D"
        );

        // Stringified `delta: "+18.7"` & group-inferred higher-is-better ranking in TableSpec
        let tab2: TableSpec = serde_json::from_value(json!({
            "caption": "Main results.",
            "column_groups": [{"title": "Quality (\\%, higher is better)", "span": 1}],
            "columns": ["QA"],
            "rows": [
                {"method": "SnapKV", "cells": [{"value": 63.4, "std": "1.5"}]},
                {"method": "SpecFold", "is_ours": true, "cells": [{"value": "82.1", "std": 0.8, "delta": "+18.7"}]}
            ]
        }))
        .unwrap();
        let tab2_tex = render_booktabs_table_tex(&tab2);
        assert!(
            tab2_tex.contains(r"\textbf{Quality (\%, higher is better)}")
                && !tab2_tex.contains(r"\textbackslash{}\%"),
            "{tab2_tex}"
        );
        assert!(
            tab2_tex.contains(r"\textbf{82.10}") && tab2_tex.contains("(+18.70)"),
            "group-header direction must bold best cell: {tab2_tex}"
        );

        // Boolean `residual_skip: true`, long-word auto-widening (`Eigendecomposition`), and
        // prose table citation notes (`"dense baseline"`) must render safely without LaTeX errors!
        let pipe = render_figure_spec_json(&json!({
            "kind": "staged_pipeline",
            "residual_skip": true,
            "stages": [
                {"stage_name": "1. Probe", "blocks": [{"title": "Eigendecomposition", "subtitle": "$G_h = U\\Lambda U^\\top$"}]},
                {"stage_name": "2. Fold", "blocks": [{"title": "Fold"}]}
            ]
        }))
        .unwrap();
        assert!(
            pipe.contains("Residual skip") && pipe.contains("Eigendecomposition"),
            "{pipe}"
        );

        let tab3: TableSpec = serde_json::from_value(json!({
            "caption": "Oracle prose citation guard.",
            "columns": ["QA"],
            "rows": [{"method": "Full-KV", "is_oracle": true, "citation": "dense baseline", "cells": [84.8]}]
        }))
        .unwrap();
        let tab3_tex = render_booktabs_table_tex(&tab3);
        assert!(
            !tab3_tex.contains("\\citep{dense baseline}") && tab3_tex.contains("(dense baseline)"),
            "{tab3_tex}"
        );

        // String inputs/outputs + bare string steps + `caption` alias in AlgorithmSpec
        let alg: AlgorithmSpec = serde_json::from_value(json!({
            "caption": "SpecFold",
            "input": "Stream X",
            "output": "Folded KV",
            "steps": ["Compute SVD", {"kind": "return", "text": "$\\widehat{K}_r$"}]
        }))
        .unwrap();
        assert!(render_algorithm_tex(&alg).contains("\\REQUIRE Stream X"));
    }

    #[test]
    fn paradigm_contrast_and_pipeline_diagrams_escape_latex_and_preserve_tikz_structure() {
        let contrast = render_figure_spec_json(&json!({
            "kind": "paradigm_contrast",
            "prior_title": "Standard 50% Heuristic_Pruning",
            "prior_steps": [
                {"title": "Dense Keys", "subtitle": "Full KV & Cache"},
                {"title": "Static Norm", "subtitle": "Ignores shift"},
                {"title": "Eviction", "subtitle": "Bridge tokens lost"}
            ],
            "failure_callout": "Fails on 100% multi_hop queries",
            "ours_title": "Spectral Routing (Ours)",
            "ours_steps": [
                {"title": "Query Stream", "subtitle": "Local cov"},
                {"title": "MP Edge", "subtitle": "Zero-param"},
                {"title": "Whitening", "subtitle": "Bounded error"}
            ],
            "invariant_callout": "Recall >= 99% under #1 bound"
        }))
        .unwrap();
        assert_eq!(contrast.matches("\\begin{tikzpicture}").count(), 1);
        assert_eq!(contrast.matches("\\end{tikzpicture}").count(), 1);
        assert_eq!(
            contrast
                .matches("\\begin{scope}[on background layer]")
                .count(),
            1
        );
        assert_eq!(contrast.matches("\\end{scope}").count(), 1);
        assert!(contrast.contains("badgeInv"), "{contrast}");
        // Special LaTeX characters in titles/subtitles/callouts must be escaped
        assert!(
            contrast.contains(r"Standard 50\% Heuristic\_Pruning"),
            "{contrast}"
        );
        assert!(contrast.contains(r"Full KV \& Cache"), "{contrast}");
        assert!(contrast.contains(r"100\% multi\_hop"), "{contrast}");
        assert!(contrast.contains(r"99\% under \#1 bound"), "{contrast}");

        // Staged pipeline dispatch + error contracts
        let pipeline = render_figure_spec_json(&json!({
            "kind": "staged_pipeline",
            "stages": [
                {
                    "stage_name": "Stage_1 & 2",
                    "blocks": [{"title": "Ingest", "subtitle": "Parse 100%", "role": "input"}],
                    "edge_label": "tokens"
                },
                {
                    "stage_name": "Audit",
                    "blocks": [{"title": "Verify", "subtitle": "Check #refs", "role": "output"}]
                }
            ]
        }))
        .unwrap();
        assert_eq!(pipeline.matches("\\begin{tikzpicture}").count(), 1);
        assert_eq!(pipeline.matches("\\end{tikzpicture}").count(), 1);
        assert!(pipeline.contains(r"Stage\_1 \& 2"), "{pipeline}");
        assert!(pipeline.contains(r"Parse 100\%"), "{pipeline}");
        assert!(pipeline.contains(r"Check \#refs"), "{pipeline}");

        assert!(render_figure_spec_json(&json!({}))
            .unwrap_err()
            .contains("missing 'kind'"));
        assert!(render_figure_spec_json(&json!({"kind": "pie"}))
            .unwrap_err()
            .starts_with("unsupported figure kind: pie"));
    }
}
