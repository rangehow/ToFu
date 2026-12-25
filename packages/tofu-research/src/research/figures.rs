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
use std::collections::HashMap;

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
            let is_style_cmd = matches!(
                cmd.as_str(),
                "textsc" | "emph" | "textbf" | "textit" | "underline" | "texttt"
            );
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

/// Curated, colorblind-safe CCF-A / ACL publication visual palette preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PalettePreset {
    /// Muted editorial academic cobalt + terracotta + emerald + plum + ochre + slate
    /// (distilled from ViT, SAM, DINOv2, NSA, Gated Attention, and top NeurIPS/ICLR/CVPR aesthetics).
    #[default]
    Editorial,
    /// Strict Okabe-Ito colorblind-safe scientific palette.
    OkabeIto,
    /// Nature Publishing Group (NPG) colorblind-tested editorial palette.
    Nature,
    /// ACL / Computational Linguistics classic publication palette harmonizing with ACL darkblue.
    Acl,
}

impl PalettePreset {
    pub fn from_name(name: Option<&str>) -> Self {
        match name.map(|s| s.trim().to_lowercase()).as_deref() {
            Some("okabe_ito" | "okabe-ito" | "colorblind") => Self::OkabeIto,
            Some("nature" | "npg" | "nature_npg") => Self::Nature,
            Some("acl" | "acl_classic" | "acl-classic" | "acl_main") => Self::Acl,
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
            Self::Nature => [
                ("tofuPrimary", "3C5488"), // NPG deep navy
                ("tofuAccent", "E64B35"),  // NPG vermilion
                ("tofuTeal", "00A087"),    // NPG emerald teal
                ("tofuPlum", "8491B4"),    // NPG periwinkle
                ("tofuAmber", "F39B7F"),   // NPG salmon
                ("tofuSlate", "4DBBD5"),   // NPG cyan
            ],
            Self::Acl => [
                ("tofuPrimary", "003B73"), // ACL deep sapphire
                ("tofuAccent", "B83A2D"),  // scholarly crimson
                ("tofuTeal", "1F7A68"),    // forest teal
                ("tofuPlum", "5B4B8A"),    // indigo plum
                ("tofuAmber", "C77D1A"),   // ochre gold
                ("tofuSlate", "5A6572"),   // neutral slate
            ],
        }
    }

    /// Primary RGB tuple `(r, g, b)` in `[0, 255]` for WCAG contrast calculation.
    fn primary_rgb(self) -> (f64, f64, f64) {
        match self {
            Self::Editorial => (31.0, 90.0, 150.0),
            Self::OkabeIto => (0.0, 114.0, 178.0),
            Self::Nature => (60.0, 84.0, 136.0),
            Self::Acl => (0.0, 59.0, 115.0),
        }
    }

    /// Emit `\definecolor` block suitable for any document preamble or standalone figure.
    pub fn preamble_colors(self) -> String {
        let mut lines = Vec::new();
        for (name, hex) in self.series_colors() {
            lines.push(format!("\\definecolor{{{name}}}{{HTML}}{{{hex}}}"));
        }
        let (tint_blue, tint_coral, tint_teal, tint_amber, tint_plum, cite_blue) = match self {
            Self::Nature => ("EDF1F8", "FDEEEB", "E8F6F4", "FEF3EE", "F1F3F8", "3C5488"),
            Self::Acl => ("EBF1F8", "FBECEB", "EAF5F2", "FCF4E8", "F1EFF7", "003B73"),
            Self::Editorial | Self::OkabeIto => {
                ("EBF2FA", "FCF0EB", "EBF6F2", "FDF6E7", "F4EEF7", "0071BC")
            }
        };
        for (name, hex) in [
            ("tofuTintBlue", tint_blue),
            ("tofuTintCoral", tint_coral),
            ("tofuTintTeal", tint_teal),
            ("tofuTintAmber", tint_amber),
            ("tofuTintPlum", tint_plum),
            ("tofuTintGray", "F4F5F7"),
            ("tofuBorder", "CBD3DC"),
            ("tofuInk", "1F2933"),
            ("tofuMuted", "64748B"),
            ("tofuGain", "217346"),
            ("tofuLoss", "B83B3B"),
            ("tofuCiteBlue", cite_blue),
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

/// Choose `"white"` or `"tofuInk"` for optimal WCAG 2.1 AA contrast on a blended
/// `tofuPrimary!pct!tofuTintGray` heatmap cell. Prefers dark ink until white attains
/// WCAG 2.1 AA normal-text contrast (>= 4.5:1) and beats dark ink, avoiding washed-out
/// white numerals on mid-tone blues.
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
    if contrast_white >= 4.5 && contrast_white >= contrast_ink {
        "white"
    } else {
        "tofuInk"
    }
}

/// Deterministic 32-bit FNV-1a hash for collision-free TeX legend/node identifiers.
fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Collect exact distinct positive x-coordinates for crisp logarithmic ticks (e.g., `8,16,32,64,128`)
/// instead of scientific-notation powers (`10^1, 10^2`) whenever 2..=7 exact data points exist.
fn exact_log_ticks(series: &[LineSeries]) -> Option<Vec<f64>> {
    let mut xs: Vec<f64> = series
        .iter()
        .flat_map(|s| s.points.iter())
        .map(|p| p.x)
        .filter(|x| x.is_finite() && *x > 0.0)
        .collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup_by(|a, b| (*a - *b).abs() <= (*a).abs().max(1.0) * 1e-6);
    if (2..=7).contains(&xs.len()) {
        Some(xs)
    } else {
        None
    }
}

/// Wrap a vertical bar category label cleanly across 2 horizontal lines at a word boundary
/// when it exceeds the single-bar slot width, avoiding awkward angled tick labels.
fn wrap_category_label_two_line(raw: &str, max_line_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_line_chars || !trimmed.contains(' ') {
        return tex_escape_math_aware(trimmed);
    }
    // Split near the horizontal midpoint on whitespace without breaking inline `$...$` math.
    let chars: Vec<char> = trimmed.chars().collect();
    let mid = chars.len() / 2;
    let mut in_math = false;
    let mut best_split: Option<usize> = None;
    let mut best_dist = usize::MAX;
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '$' {
            in_math = !in_math;
        } else if ch == ' ' && !in_math && idx > 0 && idx + 1 < chars.len() {
            let dist = idx.abs_diff(mid);
            if dist < best_dist {
                best_dist = dist;
                best_split = Some(idx);
            }
        }
    }
    if let Some(sp) = best_split {
        let left: String = chars[..sp].iter().collect();
        let right: String = chars[sp + 1..].iter().collect();
        format!(
            "{}\\\\{}",
            tex_escape_math_aware(left.trim()),
            tex_escape_math_aware(right.trim())
        )
    } else {
        tex_escape_math_aware(trimmed)
    }
}

/// Choose a balanced legend column count that avoids ragged single-entry orphan rows.
fn balanced_legend_cols(total_entries: usize, width_cm: f64) -> usize {
    if total_entries <= 3 {
        total_entries.max(1)
    } else if total_entries == 4 {
        if width_cm >= 8.2 {
            4
        } else {
            2
        }
    } else if total_entries <= 6 {
        3
    } else if width_cm >= 9.0 {
        4
    } else {
        3
    }
}

/// Required LaTeX preamble additions to render all ToFu vector figures & tables cleanly.
pub fn figure_preamble_packages(palette: PalettePreset) -> String {
    format!(
        "\\usepackage{{graphicx}}\n\
         \\usepackage{{booktabs}}\n\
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
    wrap_standalone_tex_at_width(tikz_body, palette, 15.8)
}

pub fn wrap_standalone_tex_at_width(
    tikz_body: &str,
    palette: PalettePreset,
    width_cm: f64,
) -> String {
    let trimmed = tikz_body.trim();
    let needs_minipage = trimmed.contains("\\linewidth") || trimmed.contains("\\begin{minipage}");
    let body = if needs_minipage {
        format!("\\begin{{minipage}}{{{width_cm}cm}}\n{trimmed}\n\\end{{minipage}}")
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

/// Remove a model-written float label only when its number is followed
/// by a caption delimiter and a separate, nonempty caption.
pub(super) fn figure_caption(text: &str) -> &str {
    let text = text.trim();
    let Some((prefix, rest)) = text.split_once(char::is_whitespace) else {
        return text;
    };
    if !prefix.eq_ignore_ascii_case("figure") && !prefix.eq_ignore_ascii_case("fig.") {
        return text;
    }
    let Some((label, body)) = rest.trim_start().split_once(char::is_whitespace) else {
        return text;
    };
    let Some(number) = label.strip_suffix(['.', ':']) else {
        return text;
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return text;
    }
    body.trim_start()
}

/// Wrap a standalone figure `.tex` path in a clean publication float with automatic
/// shrink-only `adjustbox{max width=\linewidth,max totalheight=...}` so wide
/// diagrams/charts NEVER overflow margins, NEVER upscale small charts, and NEVER
/// exceed LaTeX's default `\dbltopfraction` (0.70) / `\topfraction` (0.70) minus
/// caption overhead (preventing a single tall `figure*[t]` from stalling the entire
/// double-column float queue until `\clearpage` / end-of-document).
pub fn wrap_figure_float(rel_path: &str, caption: &str, label: &str, wide: bool) -> String {
    let (env, max_height_frac) = if wide {
        ("figure*", "0.58")
    } else {
        ("figure", "0.62")
    };
    format!(
        "\\begin{{{env}}}[t]\n\
         \\centering\n\
         \\begin{{adjustbox}}{{max width=\\linewidth,max totalheight={max_height_frac}\\textheight,keepaspectratio}}\n\
         \\input{{{rel_path}}}\n\
         \\end{{adjustbox}}\n\
         \\caption{{{}}}\n\
         \\label{{{}}}\n\
         \\end{{{env}}}\n",
        figure_caption(caption),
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
    // 5.75cm axis width + y-axis ticks/label (~1.6cm) = ~7.35cm, fitting official ACL 7.7cm
    // single column natively at 1.0x optical scale without downscaling or overfull hbox!
    let width = spec.width_cm.unwrap_or(5.75);
    let height = spec.height_cm.unwrap_or(4.20);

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
        "tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string(),
        "label style={font=\\sffamily\\small, color=tofuInk}".to_string(),
        "title style={font=\\sffamily\\small\\bfseries, color=tofuInk, yshift=2pt}".to_string(),
        "grid=major".to_string(),
        "grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string(),
        format!("xlabel={{{}}}", tex_escape_math_aware(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape_math_aware(&spec.ylabel)),
        "enlarge x limits=0.06".to_string(),
        "enlarge y limits=0.14".to_string(),
    ];
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
    }
    if spec.log_x {
        axis_opts.push("xmode=log".to_string());
        if let Some(ticks) = exact_log_ticks(&spec.series) {
            let tick_str: Vec<String> = ticks.iter().map(|v| fmt_num(*v, 3)).collect();
            let joined = tick_str.join(",");
            axis_opts.push(format!("xtick={{{joined}}}"));
            axis_opts.push(format!("xticklabels={{{joined}}}"));
            axis_opts.push("minor x tick num=0".to_string());
        }
    }
    let show_legend = ordered.len() > 1 || spec.reference_line.is_some();
    if show_legend {
        let total_entries = ordered.len() + usize::from(spec.reference_line.is_some());
        let cols = balanced_legend_cols(total_entries, width);
        let (leg_x, col_sep_pt) = if width <= 6.2 && cols >= 3 {
            // Center wider 3-column legends over the full figure (including left y-axis label)
            // so the legend fits cleanly inside ACL's 7.7cm single column with 0pt overfull.
            ("0.42", "3.5pt")
        } else {
            ("0.5", "6pt")
        };
        axis_opts.push(format!(
            "legend style={{draw=none, fill=none, at={{({leg_x},{})}}, anchor=south, legend columns={cols}, font=\\sffamily\\scriptsize, row sep=1pt, /tikz/every even column/.append style={{column sep={col_sep_pt}}}}}",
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
        let lw = if s.is_ours { "1.95pt" } else { "1.15pt" };
        let ms = if s.is_ours { "2.5pt" } else { "1.9pt" };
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
        // A single point has no interval to fill. Draw its uncertainty
        // explicitly, even when another series on this axis has a band.
        let single_error = has_err && s.points.len() == 1;
        if has_err && !single_error {
            let hi_pts: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| {
                    let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                    format!("({},{})", p.x, p.y + e)
                })
                .collect();
            let lo_pts: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| {
                    let e = p.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                    format!("({},{})", p.x, p.y - e)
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
            .map(|p| {
                let point = format!("({},{})", p.x, p.y);
                if single_error {
                    format!("{point} +- (0,{})", p.err.unwrap_or_default())
                } else {
                    point
                }
            })
            .collect();
        if coords.is_empty() {
            continue;
        }
        let label = if s.is_ours {
            format!("\\textbf{{{}}}", tex_escape_math_aware(&s.name))
        } else {
            tex_escape_math_aware(&s.name)
        };
        let error_options = if single_error {
            ", error bars/.cd, y dir=both, y explicit"
        } else {
            ""
        };
        plots.push(format!(
            "\\addplot[color={color}, line width={lw}{style_extra}, mark={mark}, mark size={ms}, mark options={{solid, fill={color}, draw=white, line width=0.45pt}}{error_options}] coordinates {{{}}};\n\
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
            y_min = y_min.min(*ref_y);
            y_max = y_max.max(*ref_y);
            plots.push(format!(
                "\\addplot[color=tofuMuted, dashed, line width=1.05pt, no markers] coordinates {{({},{}) ({},{})}};\n\
                 \\addlegendentry{{{}}}",
                fmt_num(x_min, 4),
                fmt_num(*ref_y, 4),
                fmt_num(x_max, 4),
                fmt_num(*ref_y, 4),
                tex_escape_math_aware(ref_label)
            ));
        }
    }

    // Normalized coordinate projection for 2D collision avoidance (vertical marker + annotations).
    let to_x = |v: f64| if spec.log_x { v.max(1e-9).ln() } else { v };
    let x_lo_raw = if x_min.is_finite() { to_x(x_min) } else { 0.0 };
    let x_hi_raw = if x_max.is_finite() { to_x(x_max) } else { 1.0 };
    let x_span = (x_hi_raw - x_lo_raw).max(1e-6);
    let y_lo_raw = if y_min.is_finite() { y_min } else { 0.0 };
    let y_hi_raw = if y_max.is_finite() { y_max } else { 1.0 };
    let y_span = (y_hi_raw - y_lo_raw).max(1e-6);
    let ax_x0 = x_lo_raw - 0.06 * x_span;
    let ax_x1 = x_hi_raw + 0.06 * x_span;
    let ax_y0 = y_lo_raw - 0.14 * y_span;
    let ax_y1 = y_hi_raw + 0.14 * y_span;
    let norm_x = |v: f64| (to_x(v) - ax_x0) / (ax_x1 - ax_x0);
    let norm_y = |v: f64| (v - ax_y0) / (ax_y1 - ax_y0);

    let mut obstacle_segs: Vec<((f64, f64), (f64, f64), f64)> = Vec::new();
    let mut occupied_boxes: Vec<(f64, f64, f64, f64)> = Vec::new();
    for (_, s) in &ordered {
        let pts: Vec<(f64, f64)> = s
            .points
            .iter()
            .filter(|p| p.x.is_finite() && p.y.is_finite())
            .map(|p| (norm_x(p.x), norm_y(p.y)))
            .collect();
        for &(px, py) in &pts {
            occupied_boxes.push((px - 0.028, py - 0.036, px + 0.028, py + 0.036));
        }
        for w in pts.windows(2) {
            obstacle_segs.push((w[0], w[1], 5.5));
        }
    }
    if let Some((_, ref_y)) = &spec.reference_line {
        if ref_y.is_finite() {
            let ry = norm_y(*ref_y);
            obstacle_segs.push(((0.0, ry), (1.0, ry), 5.0));
        }
    }

    if let Some((v_label, vx)) = &spec.vertical_marker {
        if vx.is_finite() && y_min.is_finite() && y_max.is_finite() {
            let vxf = norm_x(*vx);
            let on_right = vxf < 0.28;
            let (side_opt, bx0, bx1) = if on_right {
                let lw = ((v_label.chars().count() as f64) * 0.13 + 0.16) / width;
                (
                    "right, xshift=2.5pt",
                    vxf + 0.01,
                    (vxf + lw + 0.02).min(1.0),
                )
            } else {
                let lw = ((v_label.chars().count() as f64) * 0.13 + 0.16) / width;
                (
                    "left, xshift=-2.5pt",
                    (vxf - lw - 0.02).max(0.0),
                    vxf - 0.01,
                )
            };
            // Vertical marker line is a strict obstacle so annotation badges never get sliced by it.
            obstacle_segs.push(((vxf, 0.0), (vxf, 1.0), 14.0));
            occupied_boxes.push((bx0, 0.86, bx1, 1.00));
            plots.push(format!(
                "\\draw[tofuAccent!80, densely dotted, line width=0.95pt] ({{axis cs:{},0}} |- {{rel axis cs:0,0}}) -- ({{axis cs:{},0}} |- {{rel axis cs:0,1}}) node[pos=0.96, {side_opt}, font=\\sffamily\\scriptsize\\bfseries, color=tofuAccent, fill=white, fill opacity=0.90, text opacity=1, inner sep=1.4pt, rounded corners=1.5pt] {{{}}};",
                fmt_num(*vx, 4),
                fmt_num(*vx, 4),
                tex_escape_math_aware(v_label)
            ));
        }
    }

    if !spec.annotations.is_empty() || spec.vertical_marker.is_some() {
        axis_opts.push("clip=false".to_string());
    }
    let boxes_overlap = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| -> f64 {
        let ix = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
        let iy = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
        ix * iy
    };
    // Candidate placements for line annotations: (anchor, xshift_pt, yshift_pt, dx_dir, dy_dir, needs_leader)
    let ann_cands: &[(&str, f64, f64, i8, i8, bool)] = &[
        ("north", 0.0, -7.5, 0, -1, false),
        ("south", 0.0, 7.5, 0, 1, false),
        ("north east", -3.0, -7.5, -1, -1, false),
        ("south east", -3.0, 7.5, -1, 1, false),
        ("north west", 3.0, -7.5, 1, -1, false),
        ("south west", 3.0, 7.5, 1, 1, false),
        ("east", -7.5, 0.0, -1, 0, false),
        ("west", 7.5, 0.0, 1, 0, false),
        ("north east", -2.0, -15.0, -1, -1, true),
        ("north", 0.0, -16.0, 0, -1, true),
        ("south east", -2.0, 14.0, -1, 1, true),
        ("north west", 2.0, -15.0, 1, -1, true),
    ];
    for (aidx, ann) in spec.annotations.iter().enumerate() {
        if ann.x.is_finite() && ann.y.is_finite() && !ann.text.trim().is_empty() {
            let px = norm_x(ann.x);
            let py = norm_y(ann.y);
            let lw = ((ann.text.chars().count() as f64) * 0.145 + 0.28) / width;
            let lh = 0.44 / height;
            let req_anc = ann.anchor.as_deref().unwrap_or("south").trim();

            let mut best = ann_cands[0];
            let mut best_box = (px - 0.5 * lw, py, px + 0.5 * lw, py + lh);
            let mut best_score = f64::INFINITY;

            for (rank, &cand) in ann_cands.iter().enumerate() {
                let (anc, xs_pt, ys_pt, dx_dir, dy_dir, leader) = cand;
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
                let cbox = (bx0 - 0.012, by0 - 0.014, bx1 + 0.012, by1 + 0.014);
                let mut pen = (rank as f64) * 0.002 + if leader { 0.08 } else { 0.0 };
                // Prefer requested anchor direction gently when collision-free.
                if !anc.starts_with(req_anc) {
                    pen += 0.04;
                }
                for &occ in &occupied_boxes {
                    pen += 35.0 * boxes_overlap(cbox, occ);
                }
                for &(sa, sb, weight) in &obstacle_segs {
                    pen += weight * segment_intersects_box(sa, sb, cbox);
                }
                if bx0 < 0.02 {
                    pen += (0.02 - bx0) * 10.0;
                }
                if bx1 > 0.99 {
                    pen += (bx1 - 0.99) * 10.0;
                }
                if by0 < 0.03 {
                    pen += (0.03 - by0) * 10.0;
                }
                if by1 > 0.97 {
                    pen += (by1 - 0.97) * 10.0;
                }
                if pen < best_score {
                    best_score = pen;
                    best = cand;
                    best_box = cbox;
                }
            }
            occupied_boxes.push(best_box);
            let (resolved_anc, xs_pt, ys_pt, _, _, leader) = best;
            let nid = format!("lann{aidx}");
            plots.push(format!(
                "\\node[anchor={resolved_anc}, xshift={xs_pt:.1}pt, yshift={ys_pt:.1}pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, fill=tofuTintBlue, draw=tofuPrimary!55, rounded corners=2pt, inner sep=1.9pt] ({nid}) at (axis cs:{},{}) {{{}}};",
                fmt_num(ann.x, 4),
                fmt_num(ann.y, 4),
                tex_escape_math_aware(&ann.text)
            ));
            if leader {
                plots.push(format!(
                    "\\draw[tofuPrimary!70, line width=0.55pt] (axis cs:{},{}) -- ({nid});",
                    fmt_num(ann.x, 4),
                    fmt_num(ann.y, 4)
                ));
            }
        }
    }

    format!(
        "\\begin{{tikzpicture}}[font=\\sffamily]\n\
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
    let width = spec.width_cm.unwrap_or(5.75);
    let height = spec.height_cm.unwrap_or(if spec.horizontal {
        4.0_f64.max(n_cats as f64 * 0.88)
    } else {
        4.25
    });

    // Compute exact data bounds so per-bar value labels clear individual error bars
    // AND avoid colliding with any horizontal/vertical reference line.
    let mut data_min = f64::INFINITY;
    let mut data_max = f64::NEG_INFINITY;
    for s in &spec.series {
        for d in &s.values {
            if d.y.is_finite() {
                let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                data_min = data_min.min(d.y - e);
                data_max = data_max.max(d.y + e);
            }
        }
    }
    if let Some((_, ref_y)) = &spec.reference_line {
        if ref_y.is_finite() {
            data_max = data_max.max(*ref_y);
        }
    }
    let resolved_ymin = if let Some(ymin) = spec.ymin {
        Some(ymin)
    } else if !spec.horizontal && data_min.is_finite() && data_max.is_finite() && data_min > 0.0 {
        let pad = ((data_max - data_min).max(4.0) * 0.16).max(2.0);
        Some((data_min - pad).max(0.0).floor())
    } else {
        None
    };
    let eff_min = resolved_ymin.unwrap_or_else(|| data_min.min(0.0));
    let upper_pad_frac = if spec.show_values && spec.reference_line.is_some() {
        0.26_f64
    } else if spec.show_values {
        0.22_f64
    } else {
        0.14_f64
    };
    let eff_span = ((data_max - eff_min).max(1e-6)) * (1.0 + upper_pad_frac);
    let axis_cm = if spec.horizontal { width } else { height };
    let pt_per_unit = (axis_cm * 28.3465) / eff_span;

    let bar_sep_pt = if n_series > 1 { 2.0 } else { 0.0 };
    let bar_w_pt = if n_series == 1 {
        (140.0 / (n_cats as f64)).clamp(11.0, 20.0)
    } else {
        (125.0 / ((n_cats * n_series) as f64)).clamp(7.5, 13.0)
    };

    let mut axis_opts = Vec::new();
    let use_wrapped_x = !spec.horizontal && n_cats <= 5;
    let slot_chars = ((width / (n_cats as f64)) * 6.4).round() as usize;
    let sym_coords: Vec<String> = spec
        .categories
        .iter()
        .map(|c| {
            if use_wrapped_x {
                wrap_category_label_two_line(c, slot_chars.max(8))
            } else {
                tex_escape_math_aware(c)
            }
        })
        .collect();

    if spec.horizontal {
        axis_opts.push(format!("xbar={bar_sep_pt:.0}pt"));
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push(format!(
            "enlarge y limits={:.2}",
            if n_cats <= 3 { 0.30 } else { 0.18 }
        ));
        axis_opts.push(format!(
            "enlarge x limits={{upper, value={upper_pad_frac:.2}}}"
        ));
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("xmajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major y tick style=transparent".to_string());
        axis_opts
            .push("x tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string());
        axis_opts
            .push("y tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\sffamily\\small, color=tofuInk}".to_string());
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
    } else {
        let needs_rotate = !use_wrapped_x && spec.categories.iter().any(|c| c.len() > 10);
        let x_tick_extra = if needs_rotate {
            ", rotate=24, anchor=east"
        } else {
            ", align=center"
        };
        axis_opts.push(format!("ybar={bar_sep_pt:.0}pt"));
        axis_opts.push(format!("bar width={bar_w_pt:.1}pt"));
        axis_opts.push("scale only axis".to_string());
        axis_opts.push(format!("width={width:.2}cm"));
        axis_opts.push(format!("height={height:.2}cm"));
        axis_opts.push(format!(
            "enlarge x limits={:.2}",
            if n_cats <= 3 { 0.28 } else { 0.16 }
        ));
        axis_opts.push(format!(
            "enlarge y limits={{upper, value={upper_pad_frac:.2}}}"
        ));
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("ymajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major x tick style=transparent".to_string());
        let x_tick_font = if use_wrapped_x && n_cats >= 4 && width <= 6.2 {
            "\\sffamily\\scriptsize"
        } else {
            "\\sffamily\\footnotesize"
        };
        axis_opts.push(format!(
            "x tick label style={{font={x_tick_font}, color=tofuInk{x_tick_extra}}}"
        ));
        axis_opts
            .push("y tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\sffamily\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "ylabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("xtick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("xticklabels={{{}}}", tick_lbls.join(",")));
        if let Some(ymin) = resolved_ymin {
            axis_opts.push(format!("ymin={}", fmt_num(ymin, 3)));
        }
    }
    if spec.show_values || spec.reference_line.is_some() {
        axis_opts.push("clip=false".to_string());
    }

    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts.push(
            "title style={font=\\sffamily\\small\\bfseries, color=tofuInk, yshift=4pt}".to_string(),
        );
    }

    let show_legend = spec.series.len() > 1;
    if show_legend {
        let cols = balanced_legend_cols(spec.series.len(), width);
        axis_opts.push(format!(
            "legend style={{draw=none, fill=none, at={{(0.5,{})}}, anchor=south, legend columns={cols}, font=\\sffamily\\footnotesize, /tikz/every even column/.append style={{column sep=7pt}}}}",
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
    let mut value_label_nodes = Vec::new();
    let ref_val = spec
        .reference_line
        .as_ref()
        .map(|(_, v)| *v)
        .filter(|v| v.is_finite());
    // Track placed vertical bar-label heights per category `(bar_shift_pt, eff_pt)` so adjacent
    // bars in the same category never horizontally collide at identical label height.
    let mut placed_cat_labels: Vec<Vec<(f64, f64)>> = vec![Vec::new(); n_cats];

    for (s_idx, s) in spec.series.iter().enumerate() {
        let (color, fill_pct, border_lw) = if s.is_ours {
            (colors[0].0, 86, "0.85pt")
        } else {
            let c = colors[non_ours_idx % colors.len()].0;
            non_ours_idx += 1;
            (c, 58, "0.65pt")
        };
        let has_err = s
            .values
            .iter()
            .any(|d| d.err.is_some_and(|e| e.is_finite() && e > 0.0));
        let bar_shift_pt = (s_idx as f64 - (n_series as f64 - 1.0) * 0.5) * (bar_w_pt + bar_sep_pt);
        let coords: Vec<String> = s
            .values
            .iter()
            .take(n_cats)
            .enumerate()
            .filter(|(_, d)| d.y.is_finite())
            .map(|(cidx, d)| {
                let yv = d.y;
                let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                if spec.show_values {
                    let top_val = d.y + e;
                    let val_txt = yv.to_string();
                    if spec.horizontal {
                        // Avoid intersecting a vertical reference line on horizontal bars.
                        let mut anchor_val = top_val;
                        let mut xshift_pt = 2.4_f64;
                        if let Some(ry) = ref_val {
                            let gap_pt = (ry - top_val) * pt_per_unit;
                            if gap_pt > -2.0 && gap_pt < 18.0 {
                                anchor_val = top_val.max(ry);
                                xshift_pt = 3.0;
                            }
                        }
                        value_label_nodes.push(format!(
                            "\\node[anchor=west, xshift={xshift_pt:.1}pt, yshift={:.2}pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.92, text opacity=1, inner sep=0.9pt, rounded corners=1pt] at (axis cs:{},{cidx}) {{{val_txt}}};",
                            -bar_shift_pt,
                            anchor_val
                        ));
                    } else {
                        // Place each bar's label strictly above THAT bar's error cap,
                        // stepping cleanly above the horizontal reference line ONLY when the
                        // ~6.6pt `\scriptsize` digit box would actually intersect `ref_y`.
                        let mut anchor_y = top_val;
                        let mut yshift_pt = 1.4_f64;
                        if let Some(ry) = ref_val {
                            let gap_pt = (ry - top_val) * pt_per_unit;
                            if gap_pt > -1.0 && gap_pt < 6.8 {
                                anchor_y = top_val.max(ry);
                                yshift_pt = 2.0;
                            }
                        }
                        // Prevent horizontal collision between adjacent narrow bars in the same group.
                        let mut eff_pt = (anchor_y - eff_min) * pt_per_unit + yshift_pt;
                        let label_w_pt = (val_txt.len() as f64) * 3.9 + 2.0;
                        for &(prev_x, prev_y) in &placed_cat_labels[cidx] {
                            if (bar_shift_pt - prev_x).abs() < label_w_pt
                                && (eff_pt - prev_y).abs() < 6.8
                            {
                                let bump = (prev_y + 7.0) - eff_pt;
                                yshift_pt += bump.max(0.0);
                                eff_pt += bump.max(0.0);
                            }
                        }
                        placed_cat_labels[cidx].push((bar_shift_pt, eff_pt));
                        value_label_nodes.push(format!(
                            "\\node[anchor=south, xshift={bar_shift_pt:.2}pt, yshift={yshift_pt:.1}pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.92, text opacity=1, inner sep=0.8pt, rounded corners=1pt] at (axis cs:{cidx},{}) {{{val_txt}}};",
                            anchor_y
                        ));
                    }
                }
                if spec.horizontal {
                    if has_err {
                        format!("({yv},{cidx}) +- ({e},0)")
                    } else {
                        format!("({yv},{cidx})")
                    }
                } else if has_err {
                    format!("({cidx},{yv}) +- (0,{e})")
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
                "\\draw[tofuMuted, dashed, line width=1.0pt] ({{axis cs:{},0}} |- {{rel axis cs:0,0}}) -- ({{axis cs:{},{last_idx}}} |- {{rel axis cs:0,1}}) node[pos=0.04, below right, font=\\sffamily\\scriptsize\\bfseries, color=tofuMuted, fill=white, fill opacity=0.90, text opacity=1, inner sep=1.2pt, rounded corners=1pt] {{{}}};",
                fmt_num(*ref_y, 3),
                fmt_num(*ref_y, 3),
                tex_escape_math_aware(ref_lbl)
            ));
        } else {
            // Place reference badge on the edge (left or right) with more open sky above the edge bar.
            let left_max = spec
                .series
                .iter()
                .filter_map(|s| s.values.first())
                .map(|d| d.y + d.err.unwrap_or(0.0))
                .fold(f64::NEG_INFINITY, f64::max);
            let right_max = spec
                .series
                .iter()
                .filter_map(|s| s.values.get(last_idx))
                .map(|d| d.y + d.err.unwrap_or(0.0))
                .fold(f64::NEG_INFINITY, f64::max);
            let (pos_str, anc_str) = if right_max <= left_max {
                ("0.99", "above left")
            } else {
                ("0.01", "above right")
            };
            plots.insert(
                0,
                format!(
                    "\\draw[tofuMuted, dashed, line width=0.95pt] ({{rel axis cs:0,0}} |- {{axis cs:0,{}}}) -- ({{rel axis cs:1,0}} |- {{axis cs:{last_idx},{}}}) node[pos={pos_str}, {anc_str}, yshift=1.2pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuMuted, fill=white, fill opacity=0.92, text opacity=1, inner sep=1.4pt, rounded corners=1.5pt] {{{}}};",
                    fmt_num(*ref_y, 3),
                    fmt_num(*ref_y, 3),
                    tex_escape_math_aware(ref_lbl)
                ),
            );
        }
    }
    plots.extend(value_label_nodes);

    format!(
        "\\begin{{tikzpicture}}[font=\\sffamily]\n\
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
    let width = spec.width_cm.unwrap_or(5.75);
    let height = spec.height_cm.unwrap_or(if spec.horizontal {
        3.7_f64.max(n_cats as f64 * 0.84)
    } else {
        4.20
    });
    let bar_w_pt = (130.0 / (n_cats as f64)).clamp(11.0, 20.0);
    let use_wrapped_x = !spec.horizontal && n_cats <= 5;
    let slot_chars = ((width / (n_cats as f64)) * 6.4).round() as usize;
    let sym_coords: Vec<String> = spec
        .categories
        .iter()
        .map(|c| {
            if use_wrapped_x {
                wrap_category_label_two_line(c, slot_chars.max(8))
            } else {
                tex_escape_math_aware(c)
            }
        })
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
        axis_opts.push("enlarge x limits={upper, value=0.22}".to_string());
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("xmajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major y tick style=transparent".to_string());
        axis_opts
            .push("tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\sffamily\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "xlabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("ytick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("yticklabels={{{}}}", tick_lbls.join(",")));
        axis_opts.push("y dir=reverse".to_string());
    } else {
        let needs_rotate = !use_wrapped_x && spec.categories.iter().any(|c| c.len() > 10);
        let x_tick_extra = if needs_rotate {
            ", rotate=24, anchor=east"
        } else {
            ", align=center"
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
        axis_opts.push("enlarge y limits={upper, value=0.22}".to_string());
        axis_opts.push("axis x line*=bottom".to_string());
        axis_opts.push("axis y line*=left".to_string());
        axis_opts.push("axis line style={tofuInk!85, line width=0.7pt}".to_string());
        axis_opts.push("ymajorgrids=true".to_string());
        axis_opts.push("grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string());
        axis_opts.push("tick align=outside".to_string());
        axis_opts.push("major x tick style=transparent".to_string());
        let x_tick_font = if use_wrapped_x && n_cats >= 4 && width <= 6.2 {
            "\\sffamily\\scriptsize"
        } else {
            "\\sffamily\\footnotesize"
        };
        axis_opts.push(format!(
            "x tick label style={{font={x_tick_font}, color=tofuInk{x_tick_extra}}}"
        ));
        axis_opts
            .push("y tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string());
        let tick_idx: Vec<String> = (0..n_cats).map(|i| i.to_string()).collect();
        let tick_lbls: Vec<String> = sym_coords.iter().map(|s| format!("{{{s}}}")).collect();
        axis_opts.push("label style={font=\\sffamily\\small, color=tofuInk}".to_string());
        axis_opts.push(format!(
            "ylabel={{{}}}",
            tex_escape_math_aware(&spec.ylabel)
        ));
        axis_opts.push(format!("xtick={{{}}}", tick_idx.join(",")));
        axis_opts.push(format!("xticklabels={{{}}}", tick_lbls.join(",")));
    }
    if spec.show_totals {
        axis_opts.push("clip=false".to_string());
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts.push(
            "title style={font=\\sffamily\\small\\bfseries, color=tofuInk, yshift=4pt}".to_string(),
        );
    }
    let cols = balanced_legend_cols(spec.components.len(), width);
    axis_opts.push(format!(
        "legend style={{draw=none, fill=none, at={{(0.5,{})}}, anchor=south, legend columns={cols}, font=\\sffamily\\scriptsize, /tikz/every even column/.append style={{column sep=6pt}}}}",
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
        let fill_pct = if idx == 0 { 86 } else { 72 };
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
            "\\addplot[fill={color}!{fill_pct}, draw=white, line width=0.7pt] coordinates {{{}}};\n\\addlegendentry{{{}}}",
            coords.join(" "),
            tex_escape_math_aware(&comp.name)
        ));
    }

    if spec.show_totals {
        for (cidx, &total_val) in totals.iter().enumerate() {
            let tot = fmt_num(total_val, 1);
            if spec.horizontal {
                plots.push(format!(
                    "\\node[anchor=west, xshift=3pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuInk] at (axis cs:{tot},{cidx}) {{{tot}}};"
                ));
            } else {
                plots.push(format!(
                    "\\node[anchor=south, yshift=2pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuInk] at (axis cs:{cidx},{tot}) {{{tot}}};"
                ));
            }
        }
    }

    format!(
        "\\begin{{tikzpicture}}[font=\\sffamily]\n\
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
    let width = spec.width_cm.unwrap_or(5.75);
    let height = spec.height_cm.unwrap_or(4.35);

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
        "tick label style={font=\\sffamily\\footnotesize, color=tofuInk}".to_string(),
        "label style={font=\\sffamily\\small, color=tofuInk}".to_string(),
        "grid=major".to_string(),
        "grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string(),
        "enlarge x limits=0.14".to_string(),
        "enlarge y limits=0.22".to_string(),
        "clip=false".to_string(),
        format!("xlabel={{{}}}", tex_escape_math_aware(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape_math_aware(&spec.ylabel)),
    ];
    if spec.log_x {
        axis_opts.push("xmode=log".to_string());
        let mut xs: Vec<f64> = valid.iter().map(|p| p.cost).filter(|x| *x > 0.0).collect();
        xs.sort_by(f64::total_cmp);
        xs.dedup_by(|a, b| (*a - *b).abs() <= (*a).abs().max(1.0) * 1e-6);
        if (2..=7).contains(&xs.len()) {
            let joined: String = xs
                .iter()
                .map(|v| fmt_num(*v, 2))
                .collect::<Vec<_>>()
                .join(",");
            axis_opts.push(format!("xtick={{{joined}}}"));
            axis_opts.push(format!("xticklabels={{{joined}}}"));
            axis_opts.push("minor x tick num=0".to_string());
        }
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape_math_aware(title)));
        axis_opts.push("title style={font=\\sffamily\\small\\bfseries, color=tofuInk}".to_string());
    }

    let mut body = Vec::new();
    if frontier.len() >= 2 {
        let fcoords: Vec<String> = frontier
            .iter()
            .map(|p| format!("({},{})", fmt_num(p.cost, 4), fmt_num(p.score, 4)))
            .collect();
        body.push(format!(
            "\\addplot[color=tofuPrimary!60, dashed, line width=1.05pt, no markers] coordinates {{{}}};",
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
    let y_lo = ymin_raw - 0.22 * y_span;
    let y_hi = ymax_raw + 0.22 * y_span;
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
        ("west", 6.5, 0.0, 1, 0, false),
        ("east", -6.5, 0.0, -1, 0, false),
        ("south", 0.0, 6.5, 0, 1, false),
        ("north", 0.0, -6.5, 0, -1, false),
        ("south west", 5.5, 5.5, 1, 1, false),
        ("north west", 5.5, -5.5, 1, -1, false),
        ("south east", -5.5, 5.5, -1, 1, false),
        ("north east", -5.5, -5.5, -1, -1, false),
        ("west", 12.0, 4.0, 1, 0, true),
        ("west", 12.0, -7.0, 1, 0, true),
        ("south", 0.0, 12.0, 0, 1, true),
        ("north", 0.0, -12.0, 0, -1, true),
        ("north west", 9.0, -11.0, 1, -1, true),
        ("south west", 9.0, 11.0, 1, 1, true),
        ("north east", -9.0, -11.0, -1, -1, true),
        ("south east", -9.0, 11.0, -1, 1, true),
    ];

    for (idx, p) in ordered_pts.iter().enumerate() {
        let (color, mark, scale) = if p.is_ours {
            (colors[0].0, "pentagon*", "1.55")
        } else {
            let fam_key = p.family.clone().unwrap_or_else(|| p.label.clone());
            let cidx = *family_map.entry(fam_key).or_insert_with(|| {
                let c = next_fam;
                next_fam += 1;
                c
            });
            (colors[cidx % colors.len()].0, "*", "1.20")
        };
        body.push(format!(
            "\\addplot[only marks, mark={mark}, mark options={{draw=white, line width=0.55pt, fill={color}, scale={scale}}}] coordinates {{({},{})}};",
            fmt_num(p.cost, 4),
            fmt_num(p.score, 4)
        ));

        let px = norm_x(p.cost);
        let py = norm_y(p.score);
        let char_w_cm = if p.is_ours { 0.148 } else { 0.135 };
        let lw = ((p.label.chars().count() as f64) * char_w_cm + 0.24) / width;
        let lh = 0.45 / height;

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
            let mut penalty = (c_rank as f64) * 0.0005 + if leader { 0.035 } else { 0.0 };
            for &occ in &occupied {
                penalty += 32.0 * boxes_overlap(cand_box, occ);
                if leader {
                    let lmid = (0.5 * (bx0 + bx1), 0.5 * (by0 + by1));
                    penalty += 5.0 * segment_intersects_box((px, py), lmid, occ);
                }
            }
            for &(sa, sb) in &frontier_segs {
                penalty += 4.5 * segment_intersects_box(sa, sb, cand_box);
            }
            if bx0 < 0.02 {
                penalty += (0.02 - bx0) * 7.5;
            }
            if bx1 > 0.98 {
                penalty += (bx1 - 0.98) * 7.5;
            }
            if by0 < 0.02 {
                penalty += (0.02 - by0) * 7.5;
            }
            if by1 > 0.96 {
                penalty += (by1 - 0.96) * 8.5;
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
        let pill_style = if p.is_ours {
            "color=tofuPrimary, fill=tofuTintBlue!92, draw=tofuPrimary!45, inner sep=1.6pt, rounded corners=2pt"
        } else {
            "color=tofuInk, fill=white, fill opacity=0.88, text opacity=1, inner sep=1.2pt, rounded corners=1pt"
        };
        let node_id = format!("plbl{idx}");
        body.push(format!(
            "\\node[anchor={anc}, xshift={xs_pt:.1}pt, yshift={ys_pt:.1}pt, font=\\sffamily\\scriptsize, {pill_style}] ({node_id}) at (axis cs:{},{}) {{{text}}};",
            fmt_num(p.cost, 4),
            fmt_num(p.score, 4)
        ));
        if leader {
            body.push(format!(
                "\\draw[tofuMuted!75, line width=0.55pt] (axis cs:{},{}) -- ({node_id});",
                fmt_num(p.cost, 4),
                fmt_num(p.score, 4)
            ));
        }
    }

    body.push(format!(
        "\\node[anchor={badge_anchor}, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, fill=tofuTintBlue, draw=tofuPrimary!40, rounded corners=2pt, inner sep=2.5pt] at (rel axis cs:{corner_x},{corner_y}) {{{arrow}}};"
    ));

    format!(
        "\\begin{{tikzpicture}}[font=\\sffamily]\n\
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

/// Render 2–6 aligned multi-panel scaling/comparison plots (1×2, 1×3, 2×2, or 3×2 grid)
/// sharing a single deterministic, scoped top-centered horizontal legend (`tofuLeg<hash>`),
/// with `(a)/(b)/(c)/(d)` auto-prefixes, CI bands, exact `log_x` ticks, vertical markers,
/// reference lines, and annotations per panel.
pub fn render_multipanel_line_tex(spec: &MultiPanelSpec) -> String {
    if spec.panels.is_empty() {
        return String::new();
    }
    if spec.panels.len() == 1 {
        return render_line_chart_tex(&spec.panels[0]);
    }
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let n = spec.panels.len().clamp(2, 6);
    let (grid_cols, grid_rows) = match n {
        2 => (2usize, 1usize),
        3 => (3, 1),
        4 => (2, 2),
        _ => (3, 2),
    };
    let pw = spec
        .panel_width_cm
        .unwrap_or(if grid_cols == 2 { 5.95 } else { 3.65 });
    let ph = spec
        .panel_height_cm
        .unwrap_or(if grid_rows == 1 { 3.75 } else { 3.35 });
    let h_sep = if grid_cols == 2 { 1.35 } else { 1.45 };
    let v_sep = if grid_rows > 1 { 1.98 } else { 1.50 };

    // Collect union of all series across ALL panels (including dashed preference) and optional ref line.
    let mut series_meta: Vec<(String, bool, bool)> = Vec::new();
    let mut any_ref_label: Option<String> = None;
    let mut hash_seed = String::new();
    for panel in spec.panels.iter().take(n) {
        hash_seed.push_str(panel.title.as_deref().unwrap_or(""));
        hash_seed.push('|');
        hash_seed.push_str(&panel.xlabel);
        hash_seed.push('|');
        hash_seed.push_str(&panel.ylabel);
        hash_seed.push(';');
        if any_ref_label.is_none() {
            if let Some((rl, _)) = &panel.reference_line {
                any_ref_label = Some(rl.clone());
            }
        }
        for s in &panel.series {
            hash_seed.push_str(&s.name);
            hash_seed.push(',');
            if let Some(existing) = series_meta.iter_mut().find(|(name, _, _)| name == &s.name) {
                existing.1 |= s.is_ours;
                existing.2 |= s.dashed;
            } else {
                series_meta.push((s.name.clone(), s.is_ours, s.dashed));
            }
        }
    }
    series_meta.sort_by_key(|(_, is_ours, _)| !*is_ours);
    let total_leg_entries = series_meta.len() + usize::from(any_ref_label.is_some());
    let legend_cols = balanced_legend_cols(total_leg_entries, pw * grid_cols as f64);
    let legend_name = format!("tofuLeg{:08x}", fnv1a_32(hash_seed.as_bytes()));

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[font=\\sffamily]\n");
    out.push_str(&format!(
        "\\begin{{groupplot}}[\n\
           group style={{group size={grid_cols} by {grid_rows}, horizontal sep={h_sep:.2}cm, vertical sep={v_sep:.2}cm}},\n\
           scale only axis,\n\
           width={pw:.2}cm, height={ph:.2}cm,\n\
           axis x line*=bottom, axis y line*=left,\n\
           axis line style={{tofuInk!85, line width=0.65pt}},\n\
           tick align=outside,\n\
           tick label style={{font=\\sffamily\\scriptsize, color=tofuInk}},\n\
           label style={{font=\\sffamily\\footnotesize, color=tofuInk}},\n\
           title style={{font=\\sffamily\\footnotesize\\bfseries, color=tofuInk, yshift=2pt}},\n\
           grid=major,\n\
           grid style={{dashed, tofuBorder!80, line width=0.4pt}},\n\
           enlarge x limits=0.06, enlarge y limits=0.14,\n\
         ]\n"
    ));

    for (pidx, panel) in spec.panels.iter().take(n).enumerate() {
        let mut opts = vec![
            format!("xlabel={{{}}}", tex_escape_math_aware(&panel.xlabel)),
            format!("ylabel={{{}}}", tex_escape_math_aware(&panel.ylabel)),
        ];
        let sub_letter = (b'a' + (pidx as u8)) as char;
        let panel_title = match panel
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(t) if t.starts_with('(') => tex_escape_math_aware(t),
            Some(t) => format!("({sub_letter}) {}", tex_escape_math_aware(t)),
            None => format!("({sub_letter})"),
        };
        opts.push(format!("title={{{panel_title}}}"));
        if panel.log_x {
            opts.push("xmode=log".to_string());
            if let Some(ticks) = exact_log_ticks(&panel.series) {
                let joined: String = ticks
                    .iter()
                    .map(|v| fmt_num(*v, 3))
                    .collect::<Vec<_>>()
                    .join(",");
                opts.push(format!("xtick={{{joined}}}"));
                opts.push(format!("xticklabels={{{joined}}}"));
                opts.push("minor x tick num=0".to_string());
            }
        }
        if !panel.annotations.is_empty() || panel.vertical_marker.is_some() {
            opts.push("clip=false".to_string());
        }
        if pidx == 0 && total_leg_entries > 0 {
            opts.push(format!(
                "legend to name={legend_name},\n  legend style={{draw=none, fill=none, legend columns={legend_cols}, font=\\sffamily\\footnotesize, row sep=1pt, /tikz/every even column/.append style={{column sep=8pt}}}}"
            ));
        }
        out.push_str(&format!("\\nextgroupplot[\n  {}\n]\n", opts.join(",\n  ")));

        // Emit complete union legend deterministically on panel 0 via `\addlegendimage`.
        if pidx == 0 && total_leg_entries > 0 {
            for (rank, (sname, is_ours, is_dashed)) in series_meta.iter().enumerate() {
                let color = colors[rank % colors.len()].0;
                let mark = SERIES_MARKS[rank % SERIES_MARKS.len()];
                let lw = if *is_ours { "1.8pt" } else { "1.15pt" };
                let ms = if *is_ours { "2.2pt" } else { "1.7pt" };
                let dash_opt = if *is_dashed {
                    ", densely dashed"
                } else if !*is_ours && rank >= 3 {
                    ", densely dotted"
                } else {
                    ""
                };
                let lbl = if *is_ours {
                    format!("\\textbf{{{}}}", tex_escape_math_aware(sname))
                } else {
                    tex_escape_math_aware(sname)
                };
                out.push_str(&format!(
                    "\\addlegendimage{{color={color}, line width={lw}{dash_opt}, mark={mark}, mark size={ms}, mark options={{solid, fill={color}, draw=white, line width=0.4pt}}}}\n\
                     \\addlegendentry{{{lbl}}}\n"
                ));
            }
            if let Some(ref rl) = any_ref_label {
                out.push_str(&format!(
                    "\\addlegendimage{{color=tofuMuted, dashed, line width=1.0pt, no markers}}\n\
                     \\addlegendentry{{{}}}\n",
                    tex_escape_math_aware(rl)
                ));
            }
        }

        let mut x_min = f64::INFINITY;
        let mut x_max = f64::NEG_INFINITY;
        for (rank, (sname, is_ours, _)) in series_meta.iter().enumerate() {
            let Some(s) = panel.series.iter().find(|cand| &cand.name == sname) else {
                continue;
            };
            let color = colors[rank % colors.len()].0;
            let mark = SERIES_MARKS[rank % SERIES_MARKS.len()];
            let lw = if *is_ours { "1.8pt" } else { "1.15pt" };
            let ms = if *is_ours { "2.2pt" } else { "1.7pt" };
            let dash_opt = if s.dashed {
                ", densely dashed"
            } else if !*is_ours && rank >= 3 {
                ", densely dotted"
            } else {
                ""
            };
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
                "\\addplot[color={color}, line width={lw}{dash_opt}, mark={mark}, mark size={ms}, mark options={{solid, fill={color}, draw=white, line width=0.4pt}}, forget plot] coordinates {{{}}};\n",
                coords.join(" ")
            ));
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
        if let Some((v_label, vx)) = &panel.vertical_marker {
            if vx.is_finite() {
                out.push_str(&format!(
                    "\\draw[tofuAccent!80, densely dotted, line width=0.85pt] ({{axis cs:{},0}} |- {{rel axis cs:0,0}}) -- ({{axis cs:{},0}} |- {{rel axis cs:0,1}}) node[pos=0.95, left, xshift=-1.5pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuAccent, fill=white, fill opacity=0.88, text opacity=1, inner sep=1pt] {{{}}};\n",
                    fmt_num(*vx, 4),
                    fmt_num(*vx, 4),
                    tex_escape_math_aware(v_label)
                ));
            }
        }
        for ann in &panel.annotations {
            if ann.x.is_finite() && ann.y.is_finite() && !ann.text.trim().is_empty() {
                let anc = ann.anchor.as_deref().unwrap_or("south").trim();
                out.push_str(&format!(
                    "\\node[anchor={anc}, yshift=4pt, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, fill=tofuTintBlue, draw=tofuPrimary!45, rounded corners=1.5pt, inner sep=1.4pt] at (axis cs:{},{}) {{{}}};\n",
                    fmt_num(ann.x, 4),
                    fmt_num(ann.y, 4),
                    tex_escape_math_aware(&ann.text)
                ));
            }
        }
    }
    out.push_str("\\end{groupplot}\n");
    if total_leg_entries > 0 {
        out.push_str(&format!(
            "\\node[anchor=south, yshift=22pt] at ($(group c1r1.north west)!0.5!(group c{grid_cols}r1.north east)$) {{\\pgfplotslegendfromname{{{legend_name}}}}};\n"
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
/// scaling, WCAG 2.1 AA optimal text contrast, inset gold highlight on the global optimum,
/// compact vertical colorbar (with top/mid/bottom ticks), and clean top-aligned title.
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
    let longest_col = spec
        .col_labels
        .iter()
        .map(|s| s.chars().count())
        .max()
        .unwrap_or(4);
    let cell_w = ((longest_col as f64) * 0.145 + 0.42).clamp(1.32, 2.15);
    let inner_cell_w = cell_w - 0.06;
    let cell_h = 0.68_f64;
    let inner_cell_h = cell_h - 0.04;
    let n_cols = spec
        .col_labels
        .len()
        .max(spec.values.first().map_or(0, Vec::len));
    let n_rows = spec.values.len();

    let mut out = String::new();
    out.push_str(&format!(
        "\\begin{{tikzpicture}}[\n  font=\\sffamily,\n  cell/.style={{rectangle, minimum width={inner_cell_w:.2}cm, minimum height={inner_cell_h:.2}cm, draw=white, line width=0.8pt, inner sep=0pt, font=\\sffamily\\footnotesize}}\n]\n"
    ));

    for (cidx, col) in spec.col_labels.iter().enumerate() {
        let x = (cidx as f64) * cell_w;
        out.push_str(&format!(
            "\\node[font=\\sffamily\\footnotesize\\bfseries, color=tofuInk, anchor=south] at ({x:.2}, 0.40) {{{}}};\n",
            tex_escape_math_aware(col)
        ));
    }

    let row_lbl_x = -(cell_w * 0.5) - 0.14;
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
                "\\node[font=\\sffamily\\footnotesize, color={rcol}, anchor=east] at ({row_lbl_x:.2}, {y:.2}) {{{lbl}}};\n"
            ));
        }
        for (cidx, &v) in row.iter().enumerate() {
            let x = (cidx as f64) * cell_w;
            let raw_norm = ((v - vmin) / span).clamp(0.0, 1.0);
            let norm = if higher { raw_norm } else { 1.0 - raw_norm };
            let pct_f = 10.0 + norm * 84.0;
            let pct = pct_f.round() as i64;
            let text_col = heatmap_text_color(palette, pct_f);
            let is_best = best_cell.is_some_and(|(br, bc, _)| br == ridx && bc == cidx);
            let txt = if is_hl || is_best {
                format!("\\textbf{{{}}}", fmt_num(v, decimals))
            } else {
                fmt_num(v, decimals)
            };
            out.push_str(&format!(
                "\\node[cell, fill=tofuPrimary!{pct}!tofuTintGray, text={text_col}] (hm_{ridx}_{cidx}) at ({x:.2}, {y:.2}) {{{txt}}};\n"
            ));
            if is_best {
                // Draw an inset gold frame strictly inside the cell so adjacent white gutters stay crisp.
                out.push_str(&format!(
                    "\\draw[tofuGold, line width=1.25pt, rounded corners=1pt] ([xshift=1.2pt, yshift=-1.2pt]hm_{ridx}_{cidx}.north west) rectangle ([xshift=-1.2pt, yshift=1.2pt]hm_{ridx}_{cidx}.south east);\n"
                ));
            }
        }
    }

    // Optional compact vertical scale bar on the right of the matrix with top/mid/bottom ticks.
    if spec.show_colorbar && n_rows >= 2 && n_cols >= 1 {
        let bar_x = ((n_cols - 1) as f64) * cell_w + cell_w * 0.5 + 0.34;
        let top_y = 0.30_f64;
        let bot_y = -((n_rows - 1) as f64) * cell_h - 0.30;
        let mid_y = 0.5 * (top_y + bot_y);
        let top_val = if higher { vmax } else { vmin };
        let bot_val = if higher { vmin } else { vmax };
        let mid_val = 0.5 * (vmin + vmax);
        out.push_str(&format!(
            "\\shade[top color=tofuPrimary!94!tofuTintGray, bottom color=tofuPrimary!10!tofuTintGray, draw=tofuBorder, line width=0.5pt] ({bar_x:.2}, {bot_y:.2}) rectangle ({:.2}, {top_y:.2});\n\
             \\node[anchor=west, font=\\sffamily\\scriptsize, color=tofuInk] at ({:.2}, {top_y:.2}) {{{}}};\n\
             \\node[anchor=west, font=\\sffamily\\scriptsize, color=tofuMuted] at ({:.2}, {mid_y:.2}) {{{}}};\n\
             \\node[anchor=west, font=\\sffamily\\scriptsize, color=tofuInk] at ({:.2}, {bot_y:.2}) {{{}}};\n",
            bar_x + 0.24,
            bar_x + 0.30,
            fmt_num(top_val, decimals),
            bar_x + 0.30,
            fmt_num(mid_val, decimals),
            bar_x + 0.30,
            fmt_num(bot_val, decimals),
        ));
    }

    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        // Place title cleanly at the TOP above column headers so it never duplicates the LaTeX caption below.
        out.push_str(&format!(
            "\\node[font=\\sffamily\\small\\bfseries, color=tofuInk, anchor=south, yshift=5pt] at (current bounding box.north) {{{}}};\n",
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
    // Bisector angle halfway between spoke 0 and spoke 1 so ring scale ticks NEVER collide with spokes/vertices.
    let ring_tick_ang = 90.0 - 180.0 / (k as f64);

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[font=\\sffamily\\scriptsize]\n");

    // Concentric polygon webs (4 rings, drawn outer-to-inner with subtle alternating fills)
    for ring in (1..=4).rev() {
        let frac = (ring as f64) / 4.0;
        let r = radius * frac;
        let pts: Vec<String> = (0..k)
            .map(|i| format!("({:.1}:{r:.3}cm)", angle_deg(i)))
            .collect();
        let fill_opt = if ring % 2 == 0 {
            "fill=tofuTintGray!45, "
        } else {
            "fill=white, "
        };
        let style = if ring == 4 {
            "draw=tofuBorder, line width=0.65pt"
        } else {
            "draw=tofuBorder!75, densely dashed, line width=0.45pt"
        };
        out.push_str(&format!(
            "  \\filldraw[{fill_opt}{style}] {} -- cycle;\n",
            pts.join(" -- ")
        ));
    }

    // Radial spokes & non-overlapping sans-serif axis labels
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
            "  \\node[anchor={anchor}, font=\\sffamily\\footnotesize\\bfseries, color=tofuInk] at ({ang:.1}:{lbl_r:.3}cm) {{{}}};\n",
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
            ("1.75pt", "0.18", "")
        } else {
            ("1.10pt", "0.06", ", densely dashed")
        };
        out.push_str(&format!(
            "  \\filldraw[draw={color}, fill={color}, fill opacity={fill_op}, line width={lw}{dash}] {} -- cycle;\n",
            pts.join(" -- ")
        ));
        for pt in &pts {
            let dot_r = if s.is_ours { "2.3pt" } else { "1.65pt" };
            out.push_str(&format!(
                "  \\filldraw[fill={color}, draw=white, line width=0.45pt] {pt} circle ({dot_r});\n"
            ));
        }
    }

    // Ring numeric tick labels placed cleanly on the intermediate bisector angle with white pills
    for ring in 1..=4 {
        let frac = (ring as f64) / 4.0;
        // Distance to polygon edge midpoint along the bisector is r * cos(pi/k).
        let r_edge = radius * frac * (std::f64::consts::PI / (k as f64)).cos();
        let ring_val = vmin + frac * span;
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize, color=tofuMuted, fill=white, fill opacity=0.84, text opacity=1, inner sep=0.9pt, rounded corners=1pt] at ({ring_tick_ang:.1}:{r_edge:.3}cm) {{{}}};\n",
            fmt_num(ring_val, 0)
        ));
    }

    // Clean top legend dynamically anchored above the radar bounding box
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
            "\\tikz[baseline=-0.5ex]\\draw[{color}, line width=1.45pt{dash}] (0,0) -- (0.38,0);\\,{lbl}"
        ));
    }
    out.push_str(&format!(
        "  \\node[anchor=south, yshift=7pt, font=\\sffamily\\footnotesize, color=tofuInk] at (current bounding box.north) {{{}}};\n",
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
    /// Compact horizontal geometry (~8cm native width) used when nested inside a composite teaser
    /// so Panel (a) and Panel (b) render with harmonious optical font sizes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
    /// Suppress auto-added `(a)`/`(b)` row prefixes when nested inside an outer composite panel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suppress_sublabels: bool,
}

/// Owner requirement for Figure 1 concept hero: 3–6 semantic stages that walk
/// one concrete example from input through processing to output.
pub const WORKED_EXAMPLE_MIN_STAGES: usize = 3;
pub const WORKED_EXAMPLE_MAX_STAGES: usize = 6;

/// One semantic stage of a worked-example flow. `short_label` is a concrete
/// noun phrase or verb naming the visible object/action in the example; it is
/// never a metric, result, bullet list or sentence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkedExampleStage {
    #[serde(alias = "label", alias = "title", alias = "name", alias = "text")]
    pub short_label: String,
    #[serde(default)]
    pub role: Option<String>,
    /// Optional workspace-relative path to a crisp zero-text T2I visual icon/vignette
    /// composited cleanly inside this stage node.
    #[serde(default, alias = "image_path", alias = "icon_path")]
    pub visual_asset: Option<String>,
}

/// Concept/hero Figure 1: a concrete everyday worked example (`concrete_example`,
/// rendered as a header) walked through 3–6 semantic stages (`input` ->
/// `process`* -> `output`). Metrics and experimental results belong in charts
/// and captions, not in this schematic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkedExampleSpec {
    #[serde(default, alias = "example", alias = "scenario")]
    pub concrete_example: String,
    #[serde(alias = "blocks", alias = "steps")]
    pub stages: Vec<WorkedExampleStage>,
    /// Optional workspace-relative path to a zero-text T2I visual metaphor plate
    /// rendered alongside the worked-example stages.
    #[serde(default, alias = "image_path", alias = "illustration_path")]
    pub hero_visual_asset: Option<String>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// One vector callout placed in normalized `[0, 1] x [0, 1]` coordinates over an
/// embedded T2I illustration or visual graphic (`x=0` left, `x=1` right, `y=0` bottom, `y=1` top).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphicCallout {
    pub label: String,
    /// Anchor coordinates of the callout pill (`0.0..=1.0`).
    pub x: f64,
    pub y: f64,
    /// Optional target coordinates (`0.0..=1.0`) pointed to by a crisp leader arrow.
    #[serde(default)]
    pub target_x: Option<f64>,
    #[serde(default)]
    pub target_y: Option<f64>,
    /// Semantic tone: `primary | accent | success | failure | neutral`.
    #[serde(default)]
    pub tone: Option<String>,
}

/// Optional normalized highlight rectangle `[x1, y1] -> [x2, y2]` on an annotated graphic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphicHighlightBox {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub tone: Option<String>,
}

/// Organic T2I + pure-vector annotated graphic: embeds a zero-text illustration or
/// visual plate inside a palette-harmonized rounded TikZ frame and layers razor-sharp
/// LaTeX typography, math symbols, leader arrows, and highlight regions over it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotatedGraphicSpec {
    #[serde(alias = "asset_path", alias = "visual_asset")]
    pub image_path: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub callouts: Vec<GraphicCallout>,
    #[serde(default)]
    pub highlights: Vec<GraphicHighlightBox>,
    #[serde(default)]
    pub takeaway: Option<String>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Engaging hero figure combining a bespoke zero-text T2I visual metaphor plate with
/// structured vector concept callouts and an intuitive mechanism flow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IllustratedHeroSpec {
    #[serde(alias = "title", alias = "scenario")]
    pub headline: String,
    #[serde(alias = "asset_path", alias = "visual_asset")]
    pub image_path: String,
    #[serde(default)]
    pub panel_label: Option<String>,
    #[serde(default)]
    pub callouts: Vec<GraphicCallout>,
    #[serde(default, alias = "stages", alias = "steps")]
    pub mechanism_steps: Vec<DiagramBlock>,
    #[serde(default)]
    pub key_insight: Option<String>,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Side-by-side intuitive visual contrast pairing two zero-text T2I illustration plates
/// (Prior Paradigm failure vignette vs. Proposed Mechanism vignette) with crisp vector
/// titles, annotations, and verdict strips.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IllustratedContrastSpec {
    #[serde(default = "default_prior_title")]
    pub prior_title: String,
    pub prior_image_path: String,
    #[serde(default)]
    pub prior_callouts: Vec<GraphicCallout>,
    pub prior_verdict: String,
    #[serde(default = "default_ours_title")]
    pub ours_title: String,
    pub ours_image_path: String,
    #[serde(default)]
    pub ours_callouts: Vec<GraphicCallout>,
    pub ours_verdict: String,
    #[serde(default)]
    pub bridge_label: Option<String>,
    #[serde(default)]
    pub takeaway: Option<String>,
    #[serde(default)]
    pub palette: Option<String>,
}

fn default_prior_title() -> String {
    "(a) Prior Paradigm".to_string()
}

fn default_ours_title() -> String {
    "(b) Proposed Mechanism".to_string()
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
            "\\textbf{{{title}}}\\\\[1.8pt]{{\\footnotesize\\color{{tofuMuted}}{}}}",
            tex_escape_math_aware(sub)
        ),
        Some(sub) => format!(
            "{{\\footnotesize\\color{{tofuMuted}}{}}}",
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
       badgeFail/.style={rectangle, rounded corners=3pt, fill=tofuTintCoral, draw=tofuAccent!80, text=tofuAccent, font=\\sffamily\\footnotesize\\bfseries, inner xsep=6pt, inner ysep=3pt},\n\
       badgeInv/.style={rectangle, rounded corners=3pt, fill=tofuTintTeal, draw=tofuTeal!85, text=tofuTeal, font=\\sffamily\\footnotesize\\bfseries, inner xsep=6pt, inner ysep=3pt}"
}

/// Render a crisp semantic legend strip anchored cleanly below `(current bounding box.south)`.
fn render_diagram_legend_anchored() -> String {
    "  \\node[anchor=north, yshift=-8pt, font=\\sffamily\\footnotesize, color=tofuInk] at (current bounding box.south) {\
     \\tikz[baseline=0.1ex]\\draw[fill=tofuTintGray, draw=tofuSlate!80, line width=0.6pt] (0,0) rectangle (0.30,0.17);\\hspace{0.45em}Input/Output \\quad \
     \\tikz[baseline=0.1ex]\\draw[fill=white, draw=tofuSlate!85, densely dashed, line width=0.6pt] (0,0) rectangle (0.30,0.17);\\hspace{0.45em}Frozen/Baseline \\quad \
     \\tikz[baseline=0.1ex]\\draw[fill=tofuTintBlue, draw=tofuPrimary, line width=0.7pt] (0,0) rectangle (0.30,0.17);\\hspace{0.45em}Proposed Module \\quad \
     \\tikz[baseline=0.1ex]\\draw[fill=tofuTintTeal, draw=tofuTeal, line width=0.7pt] (0,0) rectangle (0.30,0.17);\\hspace{0.45em}Invariant/Guarantee};\n".to_string()
}

/// Strip a redundant leading `(a) ` / `(b) ` / `(c) ` / `(d) ` sublabel prefix.
fn strip_leading_sublabel(s: &str) -> &str {
    let t = s.trim();
    let bytes = t.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'(' && bytes[1].is_ascii_lowercase() && bytes[2] == b')' {
        t[3..].trim_start()
    } else {
        t
    }
}

/// Render a guaranteed-collision-free two-row Figure 1 Paradigm-Contrast TikZ diagram
/// with symmetric container widths, inset left vertical accent stripes, equal-height boxes
/// per row, optional compact teaser mode, and math-aware labels.
/// Wrap a block label to the measured line capacity and escape each line for LaTeX.
fn format_block_label_wrapped(b: &DiagramBlock, max_chars: usize) -> String {
    let wrap = |raw: &str| -> String {
        let clean = raw.replace(['\n', '\r'], " ");
        let trimmed = clean.trim();
        if trimmed.chars().count() <= max_chars {
            return tex_escape_math_aware(trimmed);
        }
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut cur_len = 0usize;
        let mut in_math = false;
        for word in trimmed.split_whitespace() {
            let wlen = word.chars().count();
            if !cur.is_empty() && cur_len + 1 + wlen > max_chars && !in_math {
                lines.push(std::mem::take(&mut cur));
                cur_len = 0;
            }
            if !cur.is_empty() {
                cur.push(' ');
                cur_len += 1;
            }
            cur.push_str(word);
            cur_len += wlen;
            if word.chars().filter(|&c| c == '$').count() % 2 == 1 {
                in_math = !in_math;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
            .iter()
            .map(|l| tex_escape_math_aware(l))
            .collect::<Vec<_>>()
            .join("\\\\")
    };
    let title = wrap(&b.title);
    match b
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sub) if !title.is_empty() => format!(
            "\\textbf{{{title}}}\\\\[1.8pt]{{\\footnotesize\\color{{tofuMuted}}{}}}",
            wrap(sub)
        ),
        Some(sub) => format!("{{\\footnotesize\\color{{tofuMuted}}{}}}", wrap(sub)),
        None => format!("\\textbf{{{title}}}"),
    }
}

pub fn render_paradigm_contrast_tex(spec: &ParadigmContrastSpec) -> String {
    let n_prior = spec.prior_steps.len().clamp(2, 5);
    let n_ours = spec.ours_steps.len().clamp(2, 5);
    let n_cols = n_prior.max(n_ours);
    let compact = spec.compact;
    let all_pc_blocks: Vec<DiagramBlock> = spec
        .prior_steps
        .iter()
        .take(n_prior)
        .chain(spec.ours_steps.iter().take(n_ours))
        .cloned()
        .collect();
    let pad_w = if compact { 0.24 } else { 0.35 };
    // Derive width from actual label length; same 6.2 chars/cm density as uniform_row_height_cm.
    let max_label_chars = all_pc_blocks.iter().fold(1usize, |m, b| {
        let t = b.title.chars().count();
        let s = b
            .subtitle
            .as_deref()
            .map(|s| s.trim().chars().count())
            .unwrap_or(0);
        m.max(t.max(s))
    });
    let text_w =
        (max_label_chars as f64 / 6.2).clamp(min_block_text_width_cm(&all_pc_blocks, 0.0), 4.4);
    let chars_per_line = ((text_w * 6.2).round() as usize).max(12);
    let box_w = text_w + pad_w;
    let step_x = box_w + if compact { 0.56 } else { 0.92 };
    let half_span_x = ((n_cols - 1) as f64) * step_x * 0.5 + box_w * 0.5;
    let p_h = if compact {
        (uniform_row_height_cm(
            &spec.prior_steps[..n_prior.min(spec.prior_steps.len())],
            text_w,
        ) * 0.86)
            .clamp(1.12, 1.95)
    } else {
        uniform_row_height_cm(
            &spec.prior_steps[..n_prior.min(spec.prior_steps.len())],
            text_w,
        )
    };
    let o_h = if compact {
        (uniform_row_height_cm(
            &spec.ours_steps[..n_ours.min(spec.ours_steps.len())],
            text_w,
        ) * 0.86)
            .clamp(1.12, 1.95)
    } else {
        uniform_row_height_cm(
            &spec.ours_steps[..n_ours.min(spec.ours_steps.len())],
            text_w,
        )
    };
    let has_fail_badge = !spec.failure_callout.trim().is_empty();
    let has_inv_badge = !spec.invariant_callout.trim().is_empty();

    let title_gap = if compact { 0.38 } else { 0.46 };
    let badge_gap = if compact { 0.46 } else { 0.56 };
    let row_sep = if compact { 1.15 } else { 1.45 };
    let p_title_y = p_h * 0.5 + title_gap;
    let p_bottom_y = if has_fail_badge {
        -(p_h * 0.5 + badge_gap)
    } else {
        -(p_h * 0.5)
    };
    let y_ours = p_bottom_y - row_sep - o_h * 0.5 - title_gap;
    let o_title_y = y_ours + o_h * 0.5 + title_gap;
    let o_badge_y = y_ours - (o_h * 0.5 + badge_gap);

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    if compact {
        out.push_str(
            ",\n  font=\\sffamily\\scriptsize,\n  baseNode/.append style={inner xsep=4.5pt, inner ysep=4.5pt, minimum height=1.10cm}",
        );
    }
    out.push_str("\n]\n");

    // Invisible symmetric horizontal width anchors so top and bottom containers align flush left & right.
    out.push_str(&format!(
        "  \\coordinate (p_left_ref) at ({:.2}, 0);\n  \\coordinate (p_right_ref) at ({:.2}, 0);\n  \\coordinate (o_left_ref) at ({:.2}, {y_ours:.2});\n  \\coordinate (o_right_ref) at ({:.2}, {y_ours:.2});\n",
        -half_span_x, half_span_x, -half_span_x, half_span_x
    ));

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
            format_block_label_wrapped(b, chars_per_line)
        ));
        prior_names.push(name);
    }
    for i in 0..prior_names.len().saturating_sub(1) {
        let x0 = p_x0 + (i as f64) * step_x + box_w * 0.5;
        let x1 = p_x0 + ((i + 1) as f64) * step_x - box_w * 0.5;
        out.push_str(&format!(
            "  \\draw[flowArrow] ({x0:.2}, 0.00) -- ({x1:.2}, 0.00);\n"
        ));
    }
    let prior_heading = if spec.suppress_sublabels {
        tex_escape_math_aware(strip_leading_sublabel(&spec.prior_title))
    } else if spec.prior_title.trim_start().starts_with('(') {
        tex_escape_math_aware(&spec.prior_title)
    } else {
        format!("(a) {}", tex_escape_math_aware(&spec.prior_title))
    };
    let heading_font = if compact {
        "\\sffamily\\footnotesize\\bfseries"
    } else {
        "\\sffamily\\small\\bfseries"
    };
    if has_fail_badge {
        out.push_str(&format!(
            "  \\node[badgeFail] (pbadge) at (0.00, {p_bottom_y:.2}) {{$\\times$\\; {}}};\n",
            tex_escape_math_aware(&spec.failure_callout)
        ));
    }
    out.push_str(&format!(
        "  \\node[font={heading_font}, color=tofuAccent, anchor=west] (ptitle) at ({:.2}, {p_title_y:.2}) {{{prior_heading}}};\n",
        -half_span_x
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
            format_block_label_wrapped(b, chars_per_line)
        ));
        ours_names.push(name);
    }
    for i in 0..ours_names.len().saturating_sub(1) {
        let x0 = o_x0 + (i as f64) * step_x + box_w * 0.5;
        let x1 = o_x0 + ((i + 1) as f64) * step_x - box_w * 0.5;
        out.push_str(&format!(
            "  \\draw[flowArrow, color=tofuPrimary] ({x0:.2}, {y_ours:.2}) -- ({x1:.2}, {y_ours:.2});\n"
        ));
    }
    let ours_heading = if spec.suppress_sublabels {
        tex_escape_math_aware(strip_leading_sublabel(&spec.ours_title))
    } else if spec.ours_title.trim_start().starts_with('(') {
        tex_escape_math_aware(&spec.ours_title)
    } else {
        format!("(b) {}", tex_escape_math_aware(&spec.ours_title))
    };
    if has_inv_badge {
        out.push_str(&format!(
            "  \\node[badgeInv] (obadge) at (0.00, {o_badge_y:.2}) {{$\\checkmark$\\; {}}};\n",
            tex_escape_math_aware(&spec.invariant_callout)
        ));
    }
    out.push_str(&format!(
        "  \\node[font={heading_font}, color=tofuPrimary, anchor=west] (otitle) at ({:.2}, {o_title_y:.2}) {{{ours_heading}}};\n",
        -half_span_x
    ));

    let mut p_fit_parts: Vec<String> = prior_names.iter().map(|n| format!("({n})")).collect();
    p_fit_parts.push("(ptitle)".to_string());
    p_fit_parts.push("(p_left_ref)".to_string());
    p_fit_parts.push("(p_right_ref)".to_string());
    if has_fail_badge {
        p_fit_parts.push("(pbadge)".to_string());
    }
    let mut o_fit_parts: Vec<String> = ours_names.iter().map(|n| format!("({n})")).collect();
    o_fit_parts.push("(otitle)".to_string());
    o_fit_parts.push("(o_left_ref)".to_string());
    o_fit_parts.push("(o_right_ref)".to_string());
    if has_inv_badge {
        o_fit_parts.push("(obadge)".to_string());
    }
    let container_pad = if compact { "7pt" } else { "9pt" };
    out.push_str(&format!(
        "  \\begin{{scope}}[on background layer]\n\
           \\node[rectangle, rounded corners=6pt, fill=tofuTintCoral!45, draw=tofuAccent!45, dashed, line width=0.75pt, inner sep={container_pad}, path picture={{\\fill[tofuAccent!80] (path picture bounding box.south west) rectangle ([xshift=3.2pt]path picture bounding box.north west);}}, fit={}] (pbox) {{}};\n\
           \\node[rectangle, rounded corners=6pt, fill=tofuTintBlue!55, draw=tofuPrimary!55, line width=0.85pt, inner sep={container_pad}, path picture={{\\fill[tofuPrimary] (path picture bounding box.south west) rectangle ([xshift=3.2pt]path picture bounding box.north west);}}, fit={}] (obox) {{}};\n\
         \\end{{scope}}\n\
         \\end{{tikzpicture}}",
        p_fit_parts.join(" "),
        o_fit_parts.join(" ")
    ));
    out
}

/// An opening contrast flows down the column. TeX measures both paths before
/// placing the outcomes, so longer labels wrap instead of shrinking the type.
pub fn render_opening_contrast(spec: &ParadigmContrastSpec) -> Result<String, String> {
    let path = |steps: &[DiagramBlock]| -> Result<Vec<String>, String> {
        if steps.len() < 2 || steps.iter().any(|s| s.title.trim().is_empty()) {
            return Err("Each path needs a named input and operation".into());
        }
        Ok(steps
            .iter()
            .map(|step| {
                let title = tex_escape_math_aware(step.title.trim());
                match step
                    .subtitle
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sub) => format!(r"{title} ({})", tex_escape_math_aware(sub)),
                    None => title,
                }
            })
            .collect())
    };
    let prior = path(&spec.prior_steps)?;
    let ours = path(&spec.ours_steps)?;
    if prior == ours
        || [
            &spec.prior_title,
            &spec.ours_title,
            &spec.failure_callout,
            &spec.invariant_callout,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err("Show different operations, named paths and both consequences".into());
    }
    let shared = prior[0] == ours[0];
    let mut tex = String::from(
        r"\begingroup
\edef\tofuPathWidth{\the\dimexpr.5\linewidth-14pt\relax}
\edef\tofuPathOffset{\the\dimexpr.25\linewidth\relax}
\begin{tikzpicture}[>=Stealth, every node/.style={font=\sffamily\footnotesize, align=center, inner sep=5pt, text=tofuInk, anchor=north}, branch/.style={text width=\tofuPathWidth}, edgeLine/.style={->,line width=.7pt,rounded corners=2pt}]
",
    );
    if shared {
        tex.push_str(&format!(r"\node[text width=\dimexpr\linewidth-12pt\relax,fill=tofuTintGray] (input) at (0,0) {{{}}};
\coordinate (fork) at ([yshift=-5pt]input.south);
\coordinate (start) at ([yshift=-12pt]input.south);
\draw[tofuSlate] (input.south) -- (fork);
",prior[0]));
    } else {
        tex.push_str("\\coordinate (start) at (0,0);\n");
    }
    for (id, sign, color, title, steps) in [
        ("left", "-", "tofuAccent", &spec.prior_title, &prior),
        ("right", "", "tofuPrimary", &spec.ours_title, &ours),
    ] {
        let title = tex_escape_math_aware(title);
        let content = steps[usize::from(shared)..].join(r"\\[1pt]$\downarrow$\\[1pt]");
        tex.push_str(&format!(r"\node[branch] ({id}) at ([xshift={sign}\tofuPathOffset]start) {{\textbf{{\color{{{color}}}{title}}}\\[3pt]{content}}};
"));
        if shared {
            tex.push_str(&format!(
                "\\draw[edgeLine,{color}] (fork) -| ({id}.north);\n"
            ));
        }
    }
    tex.push_str("\\coordinate (base) at ([yshift=-10pt]current bounding box.south);\n");
    for (id, color, tint, callout) in [
        ("left", "tofuAccent", "tofuTintCoral", &spec.failure_callout),
        (
            "right",
            "tofuPrimary",
            "tofuTintBlue",
            &spec.invariant_callout,
        ),
    ] {
        tex.push_str(&format!(
            r"\node[branch,fill={tint}] ({id}out) at ({id}.south |- base) {{{}}};
\draw[edgeLine,{color}] ({id}.south) -- ({id}out.north);
",
            tex_escape_math_aware(callout)
        ));
    }
    tex.push_str("\\end{tikzpicture}\n\\endgroup");
    Ok(tex)
}

/// Normalize one worked-example stage role. The first stage is the concrete
/// `input`, the last is the `output`, and every middle stage is a `process`.
pub fn worked_example_role(role: &str) -> Option<&'static str> {
    match role.trim().to_ascii_lowercase().as_str() {
        "input" => Some("input"),
        "process" => Some("process"),
        "output" => Some("output"),
        _ => None,
    }
}

fn literal_list_bullet(text: &str) -> bool {
    text.lines().any(|line| {
        let l = line.trim_start();
        l.starts_with("- ") || l.starts_with("* ") || l.starts_with("+ ")
    })
}

/// Contract check for a schematic label: a short noun phrase or verb naming a
/// concrete object/action. It refuses numerical metric piles, bullet lists,
/// multi-line blocks and sentence prose instead of inventing length thresholds.
fn schematic_label_errors(field: &str, text: &str) -> Vec<String> {
    let t = text.trim();
    let mut errors = Vec::new();
    if t.is_empty() {
        errors.push(format!("{field} must be a nonempty short label"));
        return errors;
    }
    if t.chars().any(char::is_numeric) {
        errors.push(format!(
            "{field} {t:?} contains a number; metrics and results belong in charts and captions, not schematic labels"
        ));
    }
    if t.contains('\n') || t.contains('\r') {
        errors.push(format!(
            "{field} {t:?} is multi-line; put one short concrete noun phrase or verb per stage"
        ));
    }
    if literal_list_bullet(t)
        || t.contains("\\item")
        || t.chars()
            .any(|c| matches!(c, '•' | '●' | '▪' | '◦' | '‣' | '⁃'))
    {
        errors.push(format!(
            "{field} {t:?} is a bullet/list entry; diagram nodes hold only one short noun phrase or verb"
        ));
    }
    if t.contains(';') || t.contains(':') || t.ends_with(['.', '!', '?']) {
        errors.push(format!(
            "{field} {t:?} reads as a sentence or list; use a short concrete noun phrase or verb, with details in the caption"
        ));
    }
    errors
}

/// Validate the Figure 1 concept/hero contract. A concrete everyday example is
/// mandatory and every stage names a concrete `short_label` plus its semantic
/// `role` (`input` -> `process`* -> `output`).
pub fn worked_example_errors(spec: &WorkedExampleSpec) -> Vec<String> {
    let mut errors = schematic_label_errors("concrete_example", &spec.concrete_example);
    let n = spec.stages.len();
    if !(WORKED_EXAMPLE_MIN_STAGES..=WORKED_EXAMPLE_MAX_STAGES).contains(&n) {
        errors.push(format!(
            "concept_hero needs {WORKED_EXAMPLE_MIN_STAGES}-{WORKED_EXAMPLE_MAX_STAGES} semantic stages (input -> process -> output), got {n}"
        ));
    }
    for (idx, stage) in spec.stages.iter().enumerate() {
        let field = format!("stages[{idx}].short_label");
        errors.extend(schematic_label_errors(&field, &stage.short_label));
        let expected = if idx == 0 {
            Some("input")
        } else if idx + 1 == n {
            Some("output")
        } else {
            Some("process")
        };
        let actual = stage.role.as_deref().and_then(worked_example_role);
        match (actual, expected) {
            (Some(got), Some(want)) if got == want => {}
            (Some(got), Some(want)) => errors.push(format!(
                "stages[{idx}].role is {got:?} but a {n}-stage worked example requires {want:?} at this position (input -> process* -> output)"
            )),
            _ => errors.push(format!(
                "stages[{idx}].role must be one of input|process|output (missing or unknown role)"
            )),
        }
    }
    errors
}

/// Render a concept/hero Figure 1 as a single-column vertical worked example:
/// a concrete scenario header above 3–6 labeled stages with straight downward
/// arrows. Node text renders only the validated short label and its role tag.
pub fn render_worked_example_tex(spec: &WorkedExampleSpec) -> Result<String, String> {
    let problems = worked_example_errors(spec);
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let diagram_blocks: Vec<DiagramBlock> = spec
        .stages
        .iter()
        .map(|stage| {
            let role = stage
                .role
                .as_deref()
                .and_then(worked_example_role)
                .unwrap_or("process");
            DiagramBlock {
                title: stage.short_label.trim().to_string(),
                subtitle: Some(role.to_string()),
                role: Some(role.to_string()),
            }
        })
        .collect();
    let text_w = min_block_text_width_cm(&diagram_blocks, 4.2 - 0.35);
    let box_h = uniform_row_height_cm(&diagram_blocks, text_w);
    let row_gap = box_h + 0.62;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");
    let header_y = box_h * 0.5 + 0.55;
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, color=tofuPrimary, anchor=south] (hero_example) at (0, {header_y:.2}) {{{}}};\n",
        tex_escape_math_aware(spec.concrete_example.trim())
    ));
    if let Some(hero_img) = spec
        .hero_visual_asset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let safe_img = sanitize_tex_image_path(hero_img)?;
        let img_x = text_w * 0.5 + 2.35;
        let mid_y = -((diagram_blocks.len().saturating_sub(1) as f64) * row_gap) * 0.5;
        out.push_str(&format!(
            "  \\node[draw=tofuPrimary!35, fill=white, rounded corners=5pt, inner sep=3pt] (hero_plate) at ({img_x:.2}, {mid_y:.2}) {{\\includegraphics[width=3.2cm,keepaspectratio]{{{safe_img}}}}};\n"
        ));
    }
    for (idx, block) in diagram_blocks.iter().enumerate() {
        let y = -(idx as f64) * row_gap;
        let style = match block.role.as_deref() {
            Some("input") => "ioNode",
            Some("output") => "invNode",
            _ => "novelNode",
        };
        let label_content = if let Some(asset) = spec
            .stages
            .get(idx)
            .and_then(|s| s.visual_asset.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let safe_asset = sanitize_tex_image_path(asset)?;
            format!(
                "\\begin{{tabular}}{{@{{}}m{{0.72cm}}@{{}}@{{}}m{{{:.2}cm}}@{{}}}}\\includegraphics[width=0.66cm,height=0.66cm,keepaspectratio]{{{safe_asset}}} & {}\\end{{tabular}}",
                (text_w - 0.85).max(1.8),
                format_block_label(block)
            )
        } else {
            format_block_label(block)
        };
        out.push_str(&format!(
            "  \\node[{style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] (n{idx}) at (0, {y:.2}) {{{label_content}}};\n"
        ));
    }
    for idx in 0..diagram_blocks.len().saturating_sub(1) {
        out.push_str(&format!(
            "  \\draw[flowArrow] (n{idx}.south) -- (n{}.north);\n",
            idx + 1
        ));
    }
    out.push_str("\\end{tikzpicture}");
    Ok(out)
}

fn sanitize_tex_image_path(raw: &str) -> Result<String, String> {
    let clean = raw.trim().replace('\\', "/");
    if clean.is_empty()
        || clean.starts_with('/')
        || clean.contains("..")
        || clean
            .chars()
            .any(|c| matches!(c, '{' | '}' | '%' | '$' | '#' | '&' | '~' | '\n' | '\r'))
    {
        return Err(format!("unsafe or invalid figure image_path: {raw:?}"));
    }
    Ok(clean)
}

fn callout_colors(tone: Option<&str>) -> (&'static str, &'static str) {
    match tone
        .unwrap_or("primary")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "accent" | "warm" | "highlight" => ("tofuAccent", "tofuAccentBg"),
        "success" | "ours" | "gain" | "invariant" => ("tofuGain", "tofuGainBg"),
        "failure" | "loss" | "danger" | "prior" => ("tofuLoss", "tofuLossBg"),
        "neutral" | "muted" => ("tofuMuted", "tofuNeutralBg"),
        _ => ("tofuPrimary", "tofuPrimaryBg"),
    }
}

/// Build a deterministic zero-text scientific editorial T2I prompt harmonized with
/// the paper's active palette preset. Enforces strictly ZERO text, numbers, equations,
/// or arrows inside the generated raster plate so crisp LaTeX/SVG vector layers own
/// 100% of typography and annotation.
pub fn build_t2i_illustration_prompt(
    subject: &str,
    visual_metaphor: &str,
    palette: PalettePreset,
    style_preset: Option<&str>,
) -> String {
    let (primary, accent, tertiary) = match palette {
        PalettePreset::Editorial => (
            "deep academic blue #0071BC",
            "warm terracotta #C85A32",
            "sage green #2E8B57",
        ),
        PalettePreset::OkabeIto => (
            "Okabe-Ito blue #0072B2",
            "vermilion #D55E00",
            "bluish green #009E73",
        ),
        PalettePreset::Nature => ("Nature navy #3C5488", "coral red #E64B35", "teal #00A087"),
        PalettePreset::Acl => ("ACL royal blue #2563EB", "amber #D97706", "emerald #059669"),
    };
    let style = match style_preset
        .unwrap_or("editorial_vector")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "isometric" => "clean minimalist isometric technical illustration with soft ambient occlusion and crisp geometry",
        "scientific_diagram" => "Nature/Science journal editorial scientific illustration with clean flat-shaded geometry and subtle depth",
        "story_vignette" => "playful, intuitive modern editorial spot illustration with crisp geometric silhouettes and subtle gradients",
        _ => "clean modern editorial vector-style scientific illustration with crisp silhouettes, subtle soft shading, and generous negative space",
    };
    format!(
        "Create a single {style} illustrating: {subject}. \
         Visual metaphor and concrete scene: {visual_metaphor}. \
         Color harmony: pure solid white #FFFFFF background, harmonized with {primary}, {accent}, {tertiary}, and soft neutral slate #475569; no borders, no outer frame, no background clutter, no drop-shadow box. \
         STRICT REQUIREMENT: ZERO text, ZERO letters, ZERO words, ZERO numbers, ZERO equations, ZERO labels, ZERO captions, ZERO arrows, ZERO legends, ZERO watermarks anywhere in the image. Depict the concept purely through clean, unmistakable visual objects and spatial contrast."
    )
}

/// Extract all `\includegraphics[...]{path}` targets referenced in a LaTeX figure body.
pub fn extract_includegraphics_paths(tex_body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = tex_body;
    while let Some(idx) = rest.find("\\includegraphics") {
        rest = &rest[idx + "\\includegraphics".len()..];
        let trimmed = rest.trim_start();
        let after_opt = if let Some(after_lb) = trimmed.strip_prefix('[') {
            match after_lb.find(']') {
                Some(rb) => after_lb[rb + 1..].trim_start(),
                None => break,
            }
        } else {
            trimmed
        };
        if let Some(after_lc) = after_opt.strip_prefix('{') {
            if let Some(rc) = after_lc.find('}') {
                let target = after_lc[..rc].trim();
                if !target.is_empty() && !out.iter().any(|p| p == target) {
                    out.push(target.to_string());
                }
                rest = &after_lc[rc + 1..];
                continue;
            }
        }
        break;
    }
    out
}

fn append_normalized_overlays(
    out: &mut String,
    img_node: &str,
    highlights: &[GraphicHighlightBox],
    callouts: &[GraphicCallout],
) {
    if highlights.is_empty() && callouts.is_empty() {
        return;
    }
    out.push_str(&format!(
        "  \\begin{{scope}}[x={{($({img_node}.south east)-({img_node}.south west))}}, y={{($({img_node}.north west)-({img_node}.south west))}}, shift={{({img_node}.south west)}}]\n"
    ));
    for h in highlights {
        let (stroke, fill) = callout_colors(h.tone.as_deref());
        let x1 = h.x1.clamp(0.0, 1.0);
        let y1 = h.y1.clamp(0.0, 1.0);
        let x2 = h.x2.clamp(0.0, 1.0);
        let y2 = h.y2.clamp(0.0, 1.0);
        out.push_str(&format!(
            "    \\draw[{stroke}, line width=1.1pt, dashed, rounded corners=3pt, fill={fill}, fill opacity=0.16] ({x1:.3}, {y1:.3}) rectangle ({x2:.3}, {y2:.3});\n"
        ));
        if let Some(lbl) = h.label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let cx = (x1 + x2) * 0.5;
            let ty = y2.max(y1);
            out.push_str(&format!(
                "    \\node[font=\\sffamily\\scriptsize\\bfseries, text={stroke}, fill=white, fill opacity=0.92, text opacity=1, rounded corners=2pt, inner sep=2pt, anchor=south] at ({cx:.3}, {ty:.3}) {{{}}};\n",
                tex_escape_math_aware(lbl)
            ));
        }
    }
    for (idx, c) in callouts.iter().enumerate() {
        let (stroke, fill) = callout_colors(c.tone.as_deref());
        let x = c.x.clamp(0.02, 0.98);
        let y = c.y.clamp(0.02, 0.98);
        out.push_str(&format!(
            "    \\node[draw={stroke}, line width=0.8pt, fill={fill}, fill opacity=0.95, text opacity=1, rounded corners=3pt, font=\\sffamily\\scriptsize\\bfseries, text=tofuInk, inner xsep=4pt, inner ysep=2.2pt, align=center] (co_{img_node}_{idx}) at ({x:.3}, {y:.3}) {{{}}};\n",
            tex_escape_math_aware(c.label.trim())
        ));
        if let (Some(tx), Some(ty)) = (c.target_x, c.target_y) {
            let tx = tx.clamp(0.02, 0.98);
            let ty = ty.clamp(0.02, 0.98);
            out.push_str(&format!(
                "    \\draw[-{{Stealth[length=4.5pt,width=3.6pt]}}, {stroke}, line width=0.95pt] (co_{img_node}_{idx}) -- ({tx:.3}, {ty:.3});\n"
            ));
        }
    }
    out.push_str("  \\end{scope}\n");
}

/// Render an annotated visual plate (`annotated_graphic`) combining a crisp zero-text T2I
/// illustration or qualitative visual with pure-vector LaTeX callouts & highlight boxes.
pub fn render_annotated_graphic_tex(spec: &AnnotatedGraphicSpec) -> Result<String, String> {
    let safe_img = sanitize_tex_image_path(&spec.image_path)?;
    let width_cm = spec.width_cm.unwrap_or(11.5).clamp(4.5, 16.0);
    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");
    out.push_str(&format!(
        "  \\node[draw=tofuPrimary!25, line width=0.7pt, fill=white, rounded corners=5pt, inner sep=4pt] (plate) at (0, 0) {{\\includegraphics[width={width_cm:.2}cm,keepaspectratio]{{{safe_img}}}}};\n"
    ));
    append_normalized_overlays(&mut out, "plate", &spec.highlights, &spec.callouts);
    if let Some(title) = spec
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut hdr = format!("\\textbf{{{}}}", tex_escape_math_aware(title));
        if let Some(sub) = spec
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            hdr.push_str(&format!(
                " \\textcolor{{tofuMuted}}{{\\scriptsize --- {}}}",
                tex_escape_math_aware(sub)
            ));
        }
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\small, text=tofuPrimary, anchor=south, align=center] at ($(plate.north)+(0, 0.14)$) {{{hdr}}};\n"
        ));
    }
    if let Some(take) = spec
        .takeaway
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(
            "  \\node[draw=tofuPrimary!30, fill=tofuPrimaryBg, rounded corners=3.5pt, font=\\sffamily\\scriptsize, text=tofuInk, inner xsep=6pt, inner ysep=3pt, text width={:.2}cm, align=center, anchor=north] at ($(plate.south)+(0, -0.18)$) {{{}}};\n",
            (width_cm - 0.3).max(4.0),
            tex_escape_math_aware(take)
        ));
    }
    out.push_str("\\end{tikzpicture}");
    Ok(out)
}

/// Render an engaging hero teaser (`illustrated_hero`) pairing a zero-text T2I visual
/// metaphor plate with crisp vector mechanism steps and a bold takeaway banner.
pub fn render_illustrated_hero_tex(spec: &IllustratedHeroSpec) -> Result<String, String> {
    if spec.headline.trim().is_empty() {
        return Err("illustrated_hero requires a non-empty 'headline'".to_string());
    }
    let safe_img = sanitize_tex_image_path(&spec.image_path)?;
    let has_steps = !spec.mechanism_steps.is_empty();
    let img_w = spec
        .width_cm
        .unwrap_or(if has_steps { 8.6 } else { 12.2 })
        .clamp(4.5, 15.2);

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");
    out.push_str(&format!(
        "  \\node[draw=tofuPrimary!28, line width=0.8pt, fill=white, rounded corners=5pt, inner sep=4pt] (hero_img) at (0, 0) {{\\includegraphics[width={img_w:.2}cm,keepaspectratio]{{{safe_img}}}}};\n"
    ));
    append_normalized_overlays(&mut out, "hero_img", &[], &spec.callouts);
    if let Some(badge) = spec
        .panel_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(
            "  \\node[fill=tofuPrimary, text=white, rounded corners=2.5pt, font=\\sffamily\\scriptsize\\bfseries, inner xsep=4.5pt, inner ysep=2pt, anchor=north west] at ($(hero_img.north west)+(0.12,-0.12)$) {{{}}};\n",
            tex_escape_math_aware(badge)
        ));
    }
    let mut right_anchor = "hero_img.east".to_string();
    if has_steps {
        let step_w = 4.6_f64;
        let step_h = uniform_row_height_cm(&spec.mechanism_steps, step_w - 0.3);
        let gap = step_h + 0.45;
        let total_h = (spec.mechanism_steps.len().saturating_sub(1) as f64) * gap;
        for (idx, block) in spec.mechanism_steps.iter().enumerate() {
            let dy = total_h * 0.5 - (idx as f64) * gap;
            let style = match block.role.as_deref() {
                Some("input") => "ioNode",
                Some("output") | Some("invariant") => "invNode",
                Some("failure") => "failNode",
                _ => "novelNode",
            };
            out.push_str(&format!(
                "  \\node[{style}, text width={:.2}cm, minimum height={step_h:.2}cm, anchor=west] (hs{idx}) at ($(hero_img.east)+(0.65, {dy:.2})$) {{{}}};\n",
                step_w - 0.3,
                format_block_label(block)
            ));
        }
        for idx in 0..spec.mechanism_steps.len().saturating_sub(1) {
            out.push_str(&format!(
                "  \\draw[flowArrow] (hs{idx}.south) -- (hs{}.north);\n",
                idx + 1
            ));
        }
        out.push_str("  \\draw[flowArrow, tofuPrimary, line width=1.1pt] (hero_img.east) -- ($(hero_img.east)+(0.58,0)$);\n");
        right_anchor = "hs0.east".to_string();
    }
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, text=tofuPrimary, anchor=south] (hero_example) at ($(hero_img.north west)!0.5!({right_anchor} |- hero_img.north)+(0, 0.22)$) {{{}}};\n",
        tex_escape_math_aware(spec.headline.trim())
    ));
    if let Some(insight) = spec
        .key_insight
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let banner_w = if has_steps { img_w + 5.2 } else { img_w };
        out.push_str(&format!(
            "  \\node[draw=tofuGain!55, line width=0.8pt, fill=tofuGainBg, rounded corners=4pt, font=\\sffamily\\scriptsize, text=tofuInk, inner xsep=7pt, inner ysep=3.5pt, text width={:.2}cm, align=center, anchor=north] at ($(current bounding box.south)+(0, -0.22)$) {{\\textbf{{Key Insight:}} {}}};\n",
            banner_w.clamp(6.0, 15.6),
            tex_escape_math_aware(insight)
        ));
    }
    out.push_str("\\end{tikzpicture}");
    Ok(out)
}

/// Render a side-by-side illustrated contrast (`illustrated_contrast`) pairing two zero-text
/// T2I visual vignettes (Prior failure vs. Proposed mechanism) with crisp vector titles,
/// overlays, and `×` / `✓` verdict pills.
pub fn render_illustrated_contrast_tex(spec: &IllustratedContrastSpec) -> Result<String, String> {
    let prior_img = sanitize_tex_image_path(&spec.prior_image_path)?;
    let ours_img = sanitize_tex_image_path(&spec.ours_image_path)?;
    let panel_w = 6.8_f64;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    // Left: Prior Paradigm plate
    out.push_str(&format!(
        "  \\node[draw=tofuLoss!45, line width=0.85pt, fill=white, rounded corners=5pt, inner sep=4pt] (prior_plate) at (0, 0) {{\\includegraphics[width={panel_w:.2}cm,keepaspectratio]{{{prior_img}}}}};\n"
    ));
    append_normalized_overlays(&mut out, "prior_plate", &[], &spec.prior_callouts);
    out.push_str(&format!(
        "  \\node[fill=tofuLossBg, draw=tofuLoss!50, rounded corners=3pt, font=\\sffamily\\footnotesize\\bfseries, text=tofuLoss, inner xsep=6pt, inner ysep=2.5pt, anchor=south] at ($(prior_plate.north)+(0, 0.14)$) {{{}}};\n",
        tex_escape_math_aware(spec.prior_title.trim())
    ));
    out.push_str(&format!(
        "  \\node[draw=tofuLoss!55, fill=tofuLossBg, rounded corners=3.5pt, font=\\sffamily\\scriptsize, text=tofuLoss, text width={:.2}cm, align=center, inner xsep=5pt, inner ysep=3pt, anchor=north] (prior_v) at ($(prior_plate.south)+(0, -0.16)$) {{$\\times$\\;\\textbf{{{}}}}};\n",
        panel_w - 0.2,
        tex_escape_math_aware(spec.prior_verdict.trim())
    ));

    // Right: Proposed Mechanism plate
    out.push_str(&format!(
        "  \\node[draw=tofuGain!55, line width=0.95pt, fill=white, rounded corners=5pt, inner sep=4pt, anchor=west] (ours_plate) at ($(prior_plate.east)+(0.95, 0)$) {{\\includegraphics[width={panel_w:.2}cm,keepaspectratio]{{{ours_img}}}}};\n"
    ));
    append_normalized_overlays(&mut out, "ours_plate", &[], &spec.ours_callouts);
    out.push_str(&format!(
        "  \\node[fill=tofuGainBg, draw=tofuGain!55, rounded corners=3pt, font=\\sffamily\\footnotesize\\bfseries, text=tofuGain, inner xsep=6pt, inner ysep=2.5pt, anchor=south] at ($(ours_plate.north)+(0, 0.14)$) {{{}}};\n",
        tex_escape_math_aware(spec.ours_title.trim())
    ));
    out.push_str(&format!(
        "  \\node[draw=tofuGain!60, fill=tofuGainBg, rounded corners=3.5pt, font=\\sffamily\\scriptsize, text=tofuGain, text width={:.2}cm, align=center, inner xsep=5pt, inner ysep=3pt, anchor=north] (ours_v) at ($(ours_plate.south)+(0, -0.16)$) {{$\\checkmark$\\;\\textbf{{{}}}}};\n",
        panel_w - 0.2,
        tex_escape_math_aware(spec.ours_verdict.trim())
    ));

    // Connecting bridge arrow between prior and ours
    let bridge_lbl = spec
        .bridge_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" node[midway, above, font=\\sffamily\\scriptsize\\bfseries, text=tofuPrimary, fill=white, inner sep=1.5pt] {{{}}}", tex_escape_math_aware(s)))
        .unwrap_or_default();
    out.push_str(&format!(
        "  \\draw[-{{Stealth[length=6pt,width=4.5pt]}}, tofuPrimary, line width=1.25pt] ($(prior_plate.east)+(0.10, 0)$) -- ($(ours_plate.west)+(-0.10, 0)$){bridge_lbl};\n"
    ));

    if let Some(take) = spec
        .takeaway
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(
            "  \\node[draw=tofuPrimary!35, fill=tofuPrimaryBg, rounded corners=4pt, font=\\sffamily\\scriptsize, text=tofuInk, text width=14.6cm, align=center, inner xsep=7pt, inner ysep=3.5pt, anchor=north] at ($(current bounding box.south)+(0, -0.20)$) {{{}}};\n",
            tex_escape_math_aware(take)
        ));
    }
    out.push_str("\\end{tikzpicture}");
    Ok(out)
}

/// Render a guaranteed-collision-free multi-stage horizontal architecture diagram
/// with grouped tinted stage containers, tinted stage header pills, aligned stacked
/// sub-modules, dynamically spaced labeled arrows, smooth rounded overhead skip arc,
/// and bounding-box-anchored semantic legend.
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
    let longest_edge_chars = spec
        .stages
        .iter()
        .take(n_stages.saturating_sub(1))
        .filter_map(|s| s.edge_label.as_deref())
        .map(|s| s.trim().chars().count())
        .max()
        .unwrap_or(0);
    let edge_gap_cm = ((longest_edge_chars as f64) * 0.145 + 1.15).clamp(2.20, 3.60);
    let step_x = col_w + edge_gap_cm;
    let box_h = uniform_row_height_cm(&all_blocks, text_w);
    let row_gap = box_h + 0.58;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    let mut stage_fit_lists: Vec<(String, String)> = Vec::new();
    let mut stage_anchors: Vec<String> = Vec::new();
    let mut max_top_y = f64::NEG_INFINITY;

    for (sidx, stage) in spec.stages.iter().take(n_stages).enumerate() {
        let x = (sidx as f64) * step_x;
        let mut node_refs = Vec::new();
        let n_blocks = stage.blocks.len().max(1);
        for (bidx, b) in stage.blocks.iter().enumerate() {
            let y = ((n_blocks as f64 - 1.0) * 0.5 - (bidx as f64)) * row_gap;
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
        let top_y = ((n_blocks as f64 - 1.0) * 0.5) * row_gap + box_h * 0.5 + 0.50;
        max_top_y = max_top_y.max(top_y);
        let hdr = format!("sh{sidx}");
        out.push_str(&format!(
            "  \\node[rectangle, rounded corners=2.5pt, fill=tofuTintBlue!75, draw=tofuPrimary!30, line width=0.5pt, font=\\sffamily\\scriptsize\\bfseries, text=tofuPrimary, inner xsep=5.5pt, inner ysep=2.2pt, anchor=center] ({hdr}) at ({x:.2}, {top_y:.2}) {{{}}};\n",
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
                "  \\draw[flowArrow, line width=1.1pt, color=tofuPrimary] ({}.east) -- node[above=3pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.92, text opacity=1, inner sep=1.6pt, rounded corners=2pt] {{{}}} ({}.west);\n",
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
            let skip_y = if max_top_y.is_finite() {
                max_top_y + 0.98
            } else {
                2.50
            };
            out.push_str(&format!(
                "  \\draw[skipArrow, rounded corners=6pt] ({from_box}.north) -- ({from_box}.north |- 0,{skip_y:.2}) -- node[midway, fill=white, fill opacity=0.95, text opacity=1, inner xsep=4.5pt, inner ysep=1.5pt, rounded corners=2pt, font=\\sffamily\\scriptsize\\bfseries, text=tofuPrimary] {{{}}} ({to_box}.north |- 0,{skip_y:.2}) -- ({to_box}.north);\n",
                tex_escape_math_aware(skip_label)
            ));
        }
    }

    if spec.show_legend {
        out.push_str(&render_diagram_legend_anchored());
    }

    out.push_str("\\end{tikzpicture}");
    out
}

/// Render a guaranteed-collision-free multi-branch neural / system architecture diagram
/// (inspired by ACL 2025 Best Paper NSA Fig. 2 & CVPR 2025 Best Paper VGGT Fig. 2):
/// Input -> parallel branches (dynamically spaced by wrapped block height!) ->
/// smooth rounded bus -> circular math fusion operator -> post-fusion layers -> Output,
/// with optional overhead residual skip arc and bounding-box-anchored legend.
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
    let box_h = uniform_row_height_cm(&all_arch_blocks, text_w);
    let step_x = box_w + 0.92;
    // Guarantee generous vertical separation between adjacent dashed branch containers
    // regardless of multi-line titles or subtitles!
    let branch_gap_y = box_h + 1.38;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    // Input node at x = 0, y = 0
    let in_style = role_style(spec.input.role.as_deref().or(Some("input")));
    out.push_str(&format!(
        "  \\node[{in_style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] (arch_in) at (0, 0) {{{}}};\n",
        format_block_label(&spec.input)
    ));

    // Parallel branches centered vertically around y = 0
    let branch_start_x = step_x + 0.42;
    let mut branch_first_nodes = Vec::new();
    let mut branch_last_nodes = Vec::new();
    let mut branch_fits = Vec::new();
    let mut max_y = 0.0_f64;

    for (bidx, branch) in spec.branches.iter().take(n_branches).enumerate() {
        let y = ((n_branches as f64 - 1.0) * 0.5 - (bidx as f64)) * branch_gap_y;
        max_y = max_y.max(y);
        let n_blk = branch.blocks.len().clamp(1, 3);
        let mut refs = Vec::new();
        for (i, blk) in branch.blocks.iter().take(n_blk).enumerate() {
            let x = branch_start_x + (i as f64) * step_x;
            let nid = format!("br{bidx}n{i}");
            let style = role_style(blk.role.as_deref());
            out.push_str(&format!(
                "  \\node[{style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] ({nid}) at ({x:.2}, {y:.2}) {{{}}};\n",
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
        let lbl_y = y + box_h * 0.5 + 0.24;
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuMuted, anchor=south] ({lbl_id}) at ({lbl_x:.2}, {lbl_y:.2}) {{{}}};\n",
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

    // Smooth rounded fan-out arrows from Input to each branch start
    for first in &branch_first_nodes {
        out.push_str(&format!(
            "  \\draw[flowArrow, color=tofuPrimary, rounded corners=5pt] (arch_in.east) -- ++(0.42, 0) |- ({first}.west);\n"
        ));
    }

    // Fusion operator circle with dynamic clearance for fan-in branch edge labels
    let longest_br_edge = spec
        .branches
        .iter()
        .take(n_branches)
        .filter_map(|b| b.edge_label.as_deref())
        .map(|s| s.trim().chars().count())
        .max()
        .unwrap_or(0);
    let fanin_clearance = ((longest_br_edge as f64) * 0.14 + 1.50).clamp(2.15, 3.10);
    let fusion_x =
        branch_start_x + ((max_branch_len - 1) as f64) * step_x + box_w * 0.5 + fanin_clearance;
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
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, anchor=north, yshift=-3.5pt] at (arch_fuse.south) {{{}}};\n",
            tex_escape_math_aware(fl)
        ));
    }

    // Smooth rounded fan-in arrows from each branch tail to fusion circle
    let bus_x = fusion_x - 0.78;
    for (last, edge_lbl) in &branch_last_nodes {
        if let Some(el) = edge_lbl.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.push_str(&format!(
                "  \\draw[flowArrow, color=tofuPrimary, rounded corners=5pt] ({last}.east) -- node[pos=0.58, above=1.8pt, font=\\sffamily\\scriptsize, color=tofuInk, fill=white, fill opacity=0.92, text opacity=1, inner sep=1.2pt, rounded corners=1.5pt] {{{}}} ({bus_x:.2}, 0 |- {last}.east) |- (arch_fuse.west);\n",
                tex_escape_math_aware(el)
            ));
        } else {
            out.push_str(&format!(
                "  \\draw[flowArrow, color=tofuPrimary, rounded corners=5pt] ({last}.east) -- ({bus_x:.2}, 0 |- {last}.east) |- (arch_fuse.west);\n"
            ));
        }
    }

    // Optional post-fusion blocks
    let mut prev_anchor = "arch_fuse".to_string();
    let mut cur_x = fusion_x + 1.18 + box_w * 0.5;
    for (pidx, pb) in spec.post_blocks.iter().take(2).enumerate() {
        let nid = format!("post{pidx}");
        let style = role_style(pb.role.as_deref());
        out.push_str(&format!(
            "  \\node[{style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] ({nid}) at ({cur_x:.2}, 0) {{{}}};\n",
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
        "  \\node[{out_style}, text width={text_w:.2}cm, minimum height={box_h:.2}cm] (arch_out) at ({cur_x:.2}, 0) {{{}}};\n",
        format_block_label(&spec.output)
    ));
    out.push_str(&format!(
        "  \\draw[flowArrow, color=tofuPrimary] ({prev_anchor}.east) -- (arch_out.west);\n"
    ));

    // Optional smooth overhead residual skip connection from input to fusion operator
    if let Some(res_lbl) = spec
        .residual_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let top_arc_y = max_y + box_h * 0.5 + 1.18;
        out.push_str(&format!(
            "  \\draw[skipArrow, rounded corners=6pt] (arch_in.north) -- (0, {top_arc_y:.2}) -- node[midway, fill=white, fill opacity=0.95, text opacity=1, inner xsep=4.5pt, inner ysep=1.5pt, rounded corners=2pt, font=\\sffamily\\scriptsize\\bfseries, text=tofuPrimary] {{{}}} ({fusion_x:.2}, {top_arc_y:.2}) -- (arch_fuse.north);\n",
            tex_escape_math_aware(res_lbl)
        ));
    }

    if spec.show_legend {
        out.push_str(&render_diagram_legend_anchored());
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

/// Stack the prompt and responses at column width. Full-width displays keep
/// side-by-side responses. The column padding matches the TikZ node insets.
pub fn render_qualitative_case_tex(spec: &QualitativeCaseSpec) -> String {
    let total_w = spec.width_cm.unwrap_or(14.8);
    let col_w = (total_w - 0.48) * 0.5;
    let inner_w = total_w - 0.62;
    let col_inner_w = col_w - 0.68;

    // Equalize both comparison card heights so side-by-side bottom edges align cleanly.
    let chars_per_line = ((col_inner_w * 7.2).round() as usize).max(24);
    let est_lines = |title: &str, body: &str, verdict: &str| -> usize {
        title.chars().count().div_ceil(chars_per_line).max(1)
            + body.chars().count().div_ceil(chars_per_line).max(1)
            + verdict.chars().count().div_ceil(chars_per_line + 4).max(1)
    };
    let max_lines = est_lines(
        &spec.baseline_title,
        &spec.baseline_body,
        &spec.baseline_verdict,
    )
    .max(est_lines(
        &spec.ours_title,
        &spec.ours_body,
        &spec.ours_verdict,
    ));
    let inner_card_h = (0.70 + (max_lines as f64) * 0.36).clamp(1.90, 4.80);

    format!(
        "\\begingroup%\n\
           \\ifdim\\linewidth<{total_w:.2}cm\\relax\n\
             \\edef\\tofuPromptWidth{{\\the\\dimexpr\\linewidth-16pt\\relax}}%\n\
             \\edef\\tofuCardWidth{{\\the\\dimexpr\\linewidth-18pt\\relax}}%\n\
             \\def\\tofuAnswerAnchor{{north west}}\\def\\tofuAnswerTarget{{qbase.south west}}%\n\
             \\def\\tofuCaseBox{{\\parbox[t]}}%\n\
           \\else\n\
             \\def\\tofuPromptWidth{{{inner_w:.2}cm}}\\def\\tofuCardWidth{{{col_inner_w:.2}cm}}%\n\
             \\def\\tofuAnswerAnchor{{north east}}\\def\\tofuAnswerTarget{{qprompt.south east}}%\n\
             \\def\\tofuCaseBox{{\\parbox[t][{inner_card_h:.2}cm][s]}}%\n\
           \\fi%\n\
           \\begin{{tikzpicture}}[font=\\sffamily\\footnotesize]\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintGray, draw=tofuBorder, line width=0.75pt, text width=\\tofuPromptWidth, align=left, inner xsep=8pt, inner ysep=6.5pt] (qprompt) at (0, 0) {{\\textbf{{\\color{{tofuInk}}{}:}} {}}};\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintCoral!42, draw=tofuAccent!65, line width=0.8pt, text width=\\tofuCardWidth, align=left, inner xsep=9pt, inner ysep=7pt, path picture={{\\fill[tofuAccent] (path picture bounding box.south west) rectangle ([xshift=3.0pt]path picture bounding box.north west);}}, anchor=north west] (qbase) at ([yshift=-0.30cm]qprompt.south west) {{\\tofuCaseBox{{\\linewidth}}{{\\raggedright\\textbf{{\\color{{tofuAccent}}{}}}\\\\[3.5pt]{}\\par\\vfill\\noindent{{\\color{{tofuAccent!35}}\\rule{{\\linewidth}}{{0.4pt}}}}\\\\[3pt]{{\\scriptsize\\bfseries\\color{{tofuLoss}}$\\times$\\; {}}}}}}};\n\
           \\node[rectangle, rounded corners=4pt, fill=tofuTintBlue!48, draw=tofuPrimary!75, line width=0.85pt, text width=\\tofuCardWidth, align=left, inner xsep=9pt, inner ysep=7pt, path picture={{\\fill[tofuPrimary] (path picture bounding box.south west) rectangle ([xshift=3.0pt]path picture bounding box.north west);}}, anchor=\\tofuAnswerAnchor] (qours) at ([yshift=-0.30cm]\\tofuAnswerTarget) {{\\tofuCaseBox{{\\linewidth}}{{\\raggedright\\textbf{{\\color{{tofuPrimary}}{}}}\\\\[3.5pt]{}\\par\\vfill\\noindent{{\\color{{tofuPrimary!35}}\\rule{{\\linewidth}}{{0.4pt}}}}\\\\[3pt]{{\\scriptsize\\bfseries\\color{{tofuGain}}$\\checkmark$\\; {}}}}}}};\n\
         \\end{{tikzpicture}}%\n\\endgroup",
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

// ── 6c. Composite Multi-Panel Best-Paper Figure (2, 3, or 4 Panels) ──────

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

/// Harmonize a nested sub-panel spec inside a `composite` figure so optical font sizes
/// match across diagrams and charts (auto-enabling `compact` on `paradigm_contrast` and
/// proportional default widths on pgfplots charts).
fn harmonize_composite_panel_spec(raw: &Value, frac: f64) -> Value {
    let mut spec = raw.clone();
    if let Some(obj) = spec.as_object_mut() {
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "paradigm_contrast" | "contrast") && frac <= 0.62 {
            obj.entry("compact").or_insert(Value::Bool(true));
            obj.entry("suppress_sublabels").or_insert(Value::Bool(true));
        } else if matches!(
            kind,
            "line"
                | "scaling"
                | "curve"
                | "bar"
                | "ablation"
                | "stacked_bar"
                | "breakdown"
                | "pareto"
                | "tradeoff"
        ) && !obj.contains_key("width_cm")
        {
            // Target ~15.8cm full two-column text width minus axis labels (~1.6cm).
            let target_w = (15.8 * frac - 1.55).clamp(3.9, 7.6);
            obj.insert("width_cm".to_string(), serde_json::json!(target_w));
        }
    }
    spec
}

/// Compose 2, 3 (horizontal row), or 4 (2×2 grid) heterogeneous sub-figures (e.g.,
/// `(a) Paradigm Contrast` + `(b) Headline Scaling Curve`) with harmonized optical font
/// scale and clean deduplicated `(a)`/`(b)`/`(c)`/`(d)` subcaptions.
pub fn render_composite_tex(spec: &CompositeFigureSpec) -> Result<String, String> {
    if spec.panels.len() < 2 {
        return Err("composite figure requires at least 2 panels".to_string());
    }
    let n = spec.panels.len().min(4);
    let render_panel = |idx: usize, frac: f64| -> Result<String, String> {
        let panel = &spec.panels[idx];
        let harmonized = harmonize_composite_panel_spec(&panel.spec, frac);
        let tex = render_figure_spec_json(&harmonized)?;
        let letter = (b'a' + (idx as u8)) as char;
        let clean_cap = tex_escape_math_aware(strip_leading_sublabel(&panel.subcaption));
        Ok(format!(
            "\\begin{{minipage}}[b]{{{frac:.2}\\linewidth}}\n\
             \\centering\n\
             \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
             {tex}\n\
             \\end{{adjustbox}}\\\\[4pt]\n\
             {{\\footnotesize\\textbf{{({letter})}} {clean_cap}}}\n\
             \\end{{minipage}}"
        ))
    };

    if n == 2 {
        let lw = spec.panels[0]
            .width_fraction
            .unwrap_or(0.50)
            .clamp(0.28, 0.68);
        let rw = spec.panels[1]
            .width_fraction
            .unwrap_or((0.96 - lw).clamp(0.28, 0.68));
        Ok(format!(
            "{}\\hspace{{0.03\\linewidth}}\n{}",
            render_panel(0, lw)?,
            render_panel(1, rw)?
        ))
    } else if n == 3 {
        let default_w = 0.31_f64;
        let w0 = spec.panels[0]
            .width_fraction
            .unwrap_or(default_w)
            .clamp(0.22, 0.46);
        let w1 = spec.panels[1]
            .width_fraction
            .unwrap_or(default_w)
            .clamp(0.22, 0.46);
        let w2 = spec.panels[2]
            .width_fraction
            .unwrap_or((0.95 - w0 - w1).clamp(0.22, 0.46));
        Ok(format!(
            "{}\\hspace{{0.02\\linewidth}}\n{}\\hspace{{0.02\\linewidth}}\n{}",
            render_panel(0, w0)?,
            render_panel(1, w1)?,
            render_panel(2, w2)?
        ))
    } else {
        // 4 panels -> balanced 2×2 publication grid.
        let w = 0.48_f64;
        Ok(format!(
            "{}\\hspace{{0.03\\linewidth}}\n{}\\\\[8pt]\n{}\\hspace{{0.03\\linewidth}}\n{}",
            render_panel(0, w)?,
            render_panel(1, w)?,
            render_panel(2, w)?,
            render_panel(3, w)?
        ))
    }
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
    /// Emit full two-column `algorithm*` when true; single-column `algorithm` when false.
    #[serde(default)]
    pub wide: bool,
}

fn default_alg_title() -> String {
    "Algorithm".to_string()
}

fn default_alg_label() -> String {
    "alg:method".to_string()
}

/// Render a guaranteed-compiling, balanced `algorithm`/`algorithm*` + `algorithmic` pseudocode
/// block with crisp `Input:`/`Output:` headers, muted `▷` right-aligned comments, column-aware
/// sizing (`\footnotesize` in 1-col, `\small` in wide), complexity footer rule, and automatic
/// closing of any accidentally unclosed control blocks.
pub fn render_algorithm_tex(spec: &AlgorithmSpec) -> String {
    let env = if spec.wide { "algorithm*" } else { "algorithm" };
    let font_size = if spec.wide {
        "\\small"
    } else {
        "\\footnotesize"
    };
    let mut lines = Vec::new();
    lines.push(format!("\\begin{{{env}}}[t]"));
    lines.push(format!(
        "\\caption{{{}}}",
        tex_escape_math_aware(&spec.title)
    ));
    lines.push(format!("\\label{{{}}}", spec.label.trim()));
    lines.push(font_size.to_string());
    lines.push("\\renewcommand{\\algorithmicrequire}{\\textbf{Input:}}".to_string());
    lines.push("\\renewcommand{\\algorithmicensure}{\\textbf{Output:}}".to_string());
    lines.push(
        "\\renewcommand{\\algorithmiccomment}[1]{\\hfill {\\scriptsize\\color{tofuMuted}$\\triangleright$ #1}}"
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
    lines.push("\\end{algorithmic}".to_string());
    if let Some(comp) = spec
        .complexity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "\\vspace{{2pt}}\\noindent{{\\color{{tofuBorder}}\\rule{{\\linewidth}}{{0.4pt}}}}\\par\\vspace{{1.5pt}}\\noindent{{\\scriptsize\\color{{tofuMuted}}\\textit{{Complexity:}} {}}}",
            tex_escape_math_aware(comp)
        ));
    }
    lines.push(format!("\\end{{{env}}}"));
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

/// Render a crisp, left-accented pure-TikZ CCF-A/ACL Key Insight / Empirical Takeaway
/// callout box with rounded corners, clipped flush left accent stripe, and uniform left
/// padding across wrapped lines (zero `tcolorbox` dependency).
pub fn render_takeaway_box_tex(spec: &TakeawayBoxSpec) -> String {
    let (accent, tint) = match spec.tone.as_deref().map(str::trim) {
        Some("finding" | "teal" | "green") => ("tofuTeal", "tofuTintTeal"),
        Some("warning" | "caution" | "coral") => ("tofuAccent", "tofuTintCoral"),
        _ => ("tofuPrimary", "tofuTintBlue"),
    };
    format!(
        "\\par\\vspace{{4pt}}\\noindent\n\
         \\begin{{tikzpicture}}\n\
           \\node[rectangle, inner sep=0pt, text width=\\dimexpr\\linewidth-26pt\\relax, align=left, font=\\small] (tbody) {{\\textbf{{\\color{{{accent}}}{}:}} {}}};\n\
           \\begin{{scope}}[on background layer]\n\
             \\node[rectangle, rounded corners=3pt, fill={tint}!75, draw=tofuBorder!65, line width=0.55pt, inner sep=0pt, path picture={{\\fill[{accent}] (path picture bounding box.south west) rectangle ([xshift=3.2pt]path picture bounding box.north west);}}, fit={{([xshift=-12pt, yshift=6.5pt]tbody.north west) ([xshift=9pt, yshift=-6.5pt]tbody.south east)}}] (tbox) {{}};\n\
           \\end{{scope}}\n\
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
    /// Place caption below the table (ACL/ARR convention) instead of above (NeurIPS/ICML default).
    #[serde(default)]
    pub caption_below: bool,
    /// Optional concise footnote rendered flush below the bottom rule.
    #[serde(default)]
    pub footnote: Option<String>,
    #[serde(default)]
    pub column_groups: Vec<ColumnGroup>,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<TableRow>,
}

fn default_table_label() -> String {
    "tab:main".to_string()
}

/// Render a publication-grade CCF-A/ACL `booktabs` table:
/// - Zero vertical lines, crisp `\toprule`/`\cmidrule(lr)`/`\midrule`/`\bottomrule`
/// - Zero white rule slits above/below `\rowcolor` (`\aboverulesep=0pt`, `\belowrulesep=0pt`, `\extrarowheight=1.8pt`)
/// - Automatic bold-best (`\textbf{}`) & underline-second (`\underline{}`) per column
///   (excluding oracle reference rows)
/// - Crisp thin-spaced `\,$\pm$` uncertainty & direction-aware colored delta tags
/// - Optional ACL-style `caption_below` and compact footnote
/// - Shrink-only `\begin{adjustbox}{max width=\linewidth}` wrapper (never upscales small tables!)
pub fn render_booktabs_table_tex(spec: &TableSpec) -> String {
    let n_cols = spec.columns.len();
    if n_cols == 0 || spec.rows.is_empty() {
        return String::new();
    }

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

    let eff_dirs: Vec<Option<bool>> = spec
        .columns
        .iter()
        .enumerate()
        .map(|(cidx, col)| infer_direction(col, group_title_for_col[cidx]))
        .collect();

    // Determine best & second-best numeric values per column (excluding oracle rows).
    let mut best_second: Vec<Option<(f64, Option<f64>)>> = Vec::with_capacity(n_cols);
    for (cidx, _) in spec.columns.iter().enumerate() {
        let Some(higher) = eff_dirs[cidx] else {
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

    // Never emit a skinny centered pole in full-width `table*` when total columns
    // (row label + metrics) are <= 4 (the `booktabs_table_quality_audit` wide-table
    // threshold is 5); keep `table` (single-column in two-column venues, full-width
    // in single-column venues) so `\rowcolor` stays slit-free and margins stay tight.
    let total_cols = 1 + n_cols;
    let env = if spec.wide && total_cols >= 5 {
        "table*"
    } else {
        "table"
    };
    let col_spec = format!("l{}", "c".repeat(n_cols));
    let caption_esc = tex_escape_math_aware(spec.caption.trim());
    let mut lines = Vec::new();
    lines.push(format!("\\begin{{{env}}}[t]"));
    lines.push("\\centering".to_string());
    lines.push("\\small".to_string());
    lines.push("\\setlength{\\tabcolsep}{5.5pt}".to_string());
    lines.push("\\setlength{\\aboverulesep}{0pt}".to_string());
    lines.push("\\setlength{\\belowrulesep}{0pt}".to_string());
    lines.push("\\setlength{\\extrarowheight}{1.8pt}".to_string());
    lines.push("\\renewcommand{\\arraystretch}{1.12}".to_string());
    if !spec.caption_below {
        lines.push(format!("\\caption{{{caption_esc}}}"));
        lines.push(format!("\\label{{{}}}", spec.label.trim()));
    }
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
        let has_arrow = col.name.contains('↑')
            || col.name.contains('↓')
            || col.name.contains("\\uparrow")
            || col.name.contains("\\downarrow");
        let arrow = if has_arrow {
            ""
        } else {
            match col.higher_is_better {
                Some(true) => " $\\uparrow$",
                Some(false) => " $\\downarrow$",
                None => "",
            }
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
            let dir = eff_dirs[cidx];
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
                    let s = format_ranked_cell(*v, None, None, dec, rank, dir);
                    if row.is_oracle {
                        format!("\\textcolor{{tofuMuted}}{{{s}}}")
                    } else {
                        s
                    }
                }
                Some(TableCell::Metric { value, std, delta }) => {
                    let s = format_ranked_cell(*value, *std, *delta, dec, rank, dir);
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
    if let Some(note) = spec
        .footnote
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "\\par\\vspace{{2.5pt}}{{\\scriptsize\\color{{tofuMuted}}{}}}",
            tex_escape_math_aware(note)
        ));
    }
    if spec.caption_below {
        lines.push(format!("\\caption{{{caption_esc}}}"));
        lines.push(format!("\\label{{{}}}", spec.label.trim()));
    }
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
            "\\,{{\\scriptsize\\color{{tofuMuted}}$\\pm${s:.decimals$}}}"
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

mod results_csv;
pub use results_csv::{render_results_csv, ResultsChart};

/// Compatibility for preview callers. Publishing requires the checked result and receipt.
pub fn render_csv_auto_figure(csv_text: &str, xlabel: &str, ylabel: &str) -> Option<String> {
    render_results_csv(csv_text, xlabel, ylabel)
        .ok()
        .map(|chart| chart.tex)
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
    "concept_hero",
    "illustrated_hero",
    "illustrated_contrast",
    "annotated_graphic",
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
        "concept_hero" | "worked_example" | "hero_example" => {
            r#"{"kind":"concept_hero","concrete_example":"A café remaking a spilled oat latte","hero_visual_asset":"figures/assets/hero.png","stages":[{"short_label":"Order slip","role":"input"},{"short_label":"Steam milk","role":"process"},{"short_label":"Pour espresso","role":"process"},{"short_label":"Oat latte","role":"output"}]}"#
        }
        "illustrated_hero" => {
            r#"{"kind":"illustrated_hero","headline":"Intuitive mechanism overview","image_path":"figures/assets/hero_plate.png","callouts":[{"label":"Bottleneck","x":0.28,"y":0.78,"target_x":0.42,"target_y":0.52,"tone":"failure"}],"mechanism_steps":[{"title":"Step 1","role":"input"},{"title":"Core Fix","role":"novel"},{"title":"Result","role":"output"}],"key_insight":"One crisp sentence connecting visual metaphor to mathematical invariant."}"#
        }
        "illustrated_contrast" => {
            r#"{"kind":"illustrated_contrast","prior_title":"(a) Prior Paradigm","prior_image_path":"figures/assets/prior_plate.png","prior_verdict":"Loses critical signal","ours_title":"(b) Proposed Mechanism","ours_image_path":"figures/assets/ours_plate.png","ours_verdict":"Preserves exact invariant","bridge_label":"Key Fix","takeaway":"Side-by-side intuition."}"#
        }
        "annotated_graphic" => {
            r#"{"kind":"annotated_graphic","title":"Mechanism Plate","image_path":"figures/assets/plate.png","callouts":[{"label":"Region A ($\\Delta > 0$)","x":0.22,"y":0.82,"target_x":0.35,"target_y":0.55,"tone":"primary"}],"highlights":[{"x1":0.30,"y1":0.40,"x2":0.65,"y2":0.72,"label":"Active Zone","tone":"accent"}]}"#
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
            r#"{"kind":"concept_hero|paradigm_contrast|staged_pipeline|architecture_flow|composite|line|bar|stacked_bar|pareto|multipanel|heatmap|radar|qualitative_case", ...}"#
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
        "concept_hero" | "worked_example" | "hero_example" => {
            let parsed: WorkedExampleSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_worked_example_tex(&parsed)
        }
        "illustrated_hero" => {
            let parsed: IllustratedHeroSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_illustrated_hero_tex(&parsed)
        }
        "illustrated_contrast" => {
            let parsed: IllustratedContrastSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_illustrated_contrast_tex(&parsed)
        }
        "annotated_graphic" => {
            let parsed: AnnotatedGraphicSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_annotated_graphic_tex(&parsed)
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
    fn csv_chart_respects_the_declared_roles_even_for_one_point_per_method() {
        let tex =
            render_csv_auto_figure("series,x,y\nBaseline,10,70\nVariant,10,86", "x", "y").unwrap();
        assert!(
            tex.contains("title={x = 10}") && tex.contains("(0,70)") && tex.contains("(1,86)"),
            "{tex}"
        );
        let line =
            render_csv_auto_figure("series,x,y\nBaseline,10,70\nVariant,12,86", "x", "y").unwrap();
        assert!(
            line.contains("(10,70)") && line.contains("(12,86)"),
            "{line}"
        );
        let bars =
            render_csv_auto_figure("method,score,std\nBaseline,70,3\nVariant,86,1", "x", "y")
                .unwrap();
        assert!(
            bars.contains("ylabel={score}") && bars.contains("ybar"),
            "{bars}"
        );
    }

    #[test]
    fn csv_chart_never_drops_bad_observations_or_coerces_error_columns() {
        for bad in [
            "Variant,NaN,1",
            "Variant,86,-1",
            "Variant,86,NA",
            "Variant,86",
            "Variant,86,1,2",
            ",86,1",
        ] {
            let csv = format!("method,score,err\nBaseline,70,3\n{bad}\nOther,79,2");
            assert!(render_csv_auto_figure(&csv, "x", "y").is_none(), "{bad}");
        }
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
            tex.contains("(1,69.3)") && tex.contains(&format!("(1,{})", 68.2_f64 - 1.1)),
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
            caption_below: false,
            footnote: None,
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
        // 3 total columns (method + 2 metrics) stays single-column even when `wide: true`.
        assert!(tex.contains("\\begin{table}[t]"), "{tex}");
        assert!(!tex.contains("\\begin{table*}"), "{tex}");
    }

    #[test]
    fn float_captions_leave_numbering_to_the_template() {
        for caption in [
            "Figure 1. Same data.",
            "Fig. 1: Same data.",
            "FIGURE 1: Same data.",
        ] {
            let tex = wrap_figure_float("opening", caption, "fig:overview", false);
            assert!(tex.contains(r"\caption{Same data.}"), "{tex}");
        }
        for caption in [
            "Figure 1 shows the split.",
            "Figure 1.5 is a threshold.",
            "Figure 1.",
        ] {
            let tex = wrap_figure_float("opening", caption, "fig:overview", false);
            assert!(tex.contains(caption));
        }
    }

    #[test]
    fn wrap_figure_float_caps_height_and_wide_table_requires_five_columns() {
        let wide_fig = wrap_figure_float("figures/f1", "Cap.", "fig:1", true);
        assert!(wide_fig.contains("\\begin{figure*}[t]"), "{wide_fig}");
        assert!(
            wide_fig.contains("max totalheight=0.58\\textheight,keepaspectratio"),
            "{wide_fig}"
        );
        let narrow_fig = wrap_figure_float("figures/f2", "Cap.", "fig:2", false);
        assert!(narrow_fig.contains("\\begin{figure}[t]"), "{narrow_fig}");
        assert!(
            narrow_fig.contains("max totalheight=0.62\\textheight,keepaspectratio"),
            "{narrow_fig}"
        );

        let make_spec = |n_metrics: usize| TableSpec {
            caption: "Comparison.".into(),
            label: "tab:cmp".into(),
            wide: true,
            caption_below: false,
            footnote: None,
            column_groups: Vec::new(),
            columns: (0..n_metrics)
                .map(|i| TableColumn {
                    name: format!("M{i}"),
                    higher_is_better: Some(true),
                    decimals: Some(1),
                })
                .collect(),
            rows: vec![TableRow {
                method: "Ours".into(),
                citation: None,
                is_ours: true,
                is_oracle: false,
                rule_before: false,
                group_header: None,
                cells: (0..n_metrics).map(|_| TableCell::Number(1.0)).collect(),
            }],
        };
        let four_col = render_booktabs_table_tex(&make_spec(3));
        assert!(four_col.contains("\\begin{table}[t]"), "{four_col}");
        assert!(!four_col.contains("\\begin{table*}"), "{four_col}");
        let five_col = render_booktabs_table_tex(&make_spec(4));
        assert!(five_col.contains("\\begin{table*}[t]"), "{five_col}");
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
            wide: false,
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

    #[test]
    fn nature_and_acl_palettes_support_wcag_contrast_and_distinct_primary_hues() {
        assert_eq!(
            PalettePreset::from_name(Some("nature")),
            PalettePreset::Nature
        );
        assert_eq!(PalettePreset::from_name(Some("npg")), PalettePreset::Nature);
        assert_eq!(PalettePreset::from_name(Some("acl")), PalettePreset::Acl);
        assert_eq!(
            PalettePreset::from_name(Some("acl_classic")),
            PalettePreset::Acl
        );

        let nat_pre = PalettePreset::Nature.preamble_colors();
        let acl_pre = PalettePreset::Acl.preamble_colors();
        assert!(
            nat_pre.contains("3C5488") && nat_pre.contains("E64B35"),
            "{nat_pre}"
        );
        assert!(
            acl_pre.contains("003B73") && acl_pre.contains("B83A2D"),
            "{acl_pre}"
        );

        // WCAG contrast switches cleanly for Nature and ACL palettes too
        assert_eq!(heatmap_text_color(PalettePreset::Nature, 20.0), "tofuInk");
        assert_eq!(heatmap_text_color(PalettePreset::Nature, 85.0), "white");
        assert_eq!(heatmap_text_color(PalettePreset::Acl, 20.0), "tofuInk");
        assert_eq!(heatmap_text_color(PalettePreset::Acl, 85.0), "white");
    }

    #[test]
    fn multipanel_generates_unique_legend_names_and_supports_2x2_grid() {
        let mk_panel = |title: &str| LineChartSpec {
            xlabel: "Budget".into(),
            ylabel: "F1".into(),
            title: Some(title.into()),
            log_x: false,
            reference_line: None,
            vertical_marker: None,
            annotations: vec![],
            series: vec![LineSeries {
                name: "Ours".into(),
                is_ours: true,
                dashed: false,
                points: vec![
                    LinePoint {
                        x: 10.0,
                        y: 80.0,
                        err: None,
                    },
                    LinePoint {
                        x: 50.0,
                        y: 85.0,
                        err: None,
                    },
                ],
            }],
            width_cm: None,
            height_cm: None,
            palette: None,
        };
        let mp1 = render_multipanel_line_tex(&MultiPanelSpec {
            panels: vec![mk_panel("QA"), mk_panel("Code")],
            palette: None,
            panel_width_cm: None,
            panel_height_cm: None,
        });
        let mp2 = render_multipanel_line_tex(&MultiPanelSpec {
            panels: vec![
                mk_panel("NIAH"),
                mk_panel("RULER"),
                mk_panel("Math"),
                mk_panel("Summ"),
            ],
            palette: None,
            panel_width_cm: None,
            panel_height_cm: None,
        });
        assert!(
            mp1.contains("legend to name=tofuLeg") && mp2.contains("legend to name=tofuLeg"),
            "must use scoped legend names"
        );
        let extract_leg = |s: &str| {
            let start = s.find("legend to name=").unwrap() + "legend to name=".len();
            let end = s[start..].find([',', '\n']).unwrap();
            s[start..start + end].to_string()
        };
        assert_ne!(
            extract_leg(&mp1),
            extract_leg(&mp2),
            "distinct multipanel figures MUST NOT clobber each other's legend name"
        );
        assert!(
            mp2.contains("group size=2 by 2"),
            "4-panel multipanel must arrange in a 2 by 2 grid: {mp2}"
        );
        assert!(mp1.contains("(a) QA") && mp1.contains("(b) Code"), "{mp1}");
    }

    #[test]
    fn publication_upgrades_prevent_radar_spoke_collision_arch_overlap_and_table_rule_slits() {
        // 1. Radar ring labels must sit off the 90-degree spoke so they never hit top vertices!
        let radar = render_radar_chart_tex(&RadarChartSpec {
            axes: vec![
                "QA".into(),
                "Code".into(),
                "NIAH".into(),
                "Math".into(),
                "Speed".into(),
                "Mem".into(),
            ],
            min_val: Some(0.0),
            max_val: Some(100.0),
            series: vec![RadarSeries {
                name: "Ours".into(),
                values: vec![82.0, 77.0, 98.0, 80.0, 91.0, 88.0],
                is_ours: true,
            }],
            radius_cm: None,
            palette: None,
        });
        assert!(
            !radar.contains("at (90:"),
            "radar ring labels must not sit on the 90-degree vertical spoke: {radar}"
        );
        assert!(
            radar.contains("\\sffamily\\footnotesize\\bfseries"),
            "radar axis labels must stay sans-serif: {radar}"
        );

        // 2. Architecture flow must dynamically space branches based on wrapped block height.
        let arch = render_architecture_flow_tex(&ArchitectureFlowSpec {
            input: DiagramBlock {
                title: "Long Input Token Representation".into(),
                subtitle: Some("Streaming sequence $\\mathbb{R}^{L\\times d}$".into()),
                role: Some("input".into()),
            },
            branches: vec![
                ArchitectureBranch {
                    name: "Branch A".into(),
                    blocks: vec![DiagramBlock {
                        title: "Multi-Line Spectral Projection Operator".into(),
                        subtitle: Some("Rank-$r$ orthogonal Gram basis update".into()),
                        role: Some("novel".into()),
                    }],
                    edge_label: Some("global".into()),
                },
                ArchitectureBranch {
                    name: "Branch B".into(),
                    blocks: vec![DiagramBlock {
                        title: "Local Window".into(),
                        subtitle: Some("Exact cache".into()),
                        role: Some("frozen".into()),
                    }],
                    edge_label: Some("local".into()),
                },
            ],
            fusion_op: Some("$\\oplus$".into()),
            fusion_label: Some("Merge".into()),
            post_blocks: vec![],
            output: DiagramBlock {
                title: "Logits".into(),
                subtitle: None,
                role: Some("output".into()),
            },
            residual_label: Some("Skip".into()),
            show_legend: true,
            palette: None,
        });
        assert!(
            arch.contains("minimum height=") && arch.contains("current bounding box.south"),
            "architecture_flow must compute dynamic box heights and anchor legend to bounding box: {arch}"
        );

        // 3. Booktabs table eliminates rowcolor white rule slits, adds thin space before ±, and respects inferred direction for delta!
        let tab: TableSpec = serde_json::from_value(json!({
            "caption": "Latency comparison (lower is better).",
            "label": "tab:lat",
            "caption_below": true,
            "footnote": "Lower is better across 3 seeds.",
            "column_groups": [{"title": "Efficiency (lower is better)", "span": 1}],
            "columns": [{"name": "Latency $\\downarrow$", "decimals": 1}],
            "rows": [
                {"method": "Base", "cells": [21.4]},
                {"method": "Ours", "is_ours": true, "cells": [{"value": 14.2, "std": 0.3, "delta": -7.2}]}
            ]
        }))
        .unwrap();
        let tab_tex = render_booktabs_table_tex(&tab);
        assert!(
            tab_tex.contains("\\aboverulesep}{0pt}"),
            "must prevent white rowcolor slits: {tab_tex}"
        );
        assert!(
            tab_tex.contains("\\,{\\scriptsize"),
            "must insert thin space before +/-: {tab_tex}"
        );
        assert!(
            tab_tex.contains("\\color{tofuGain}(-7.2)"),
            "negative latency delta must be green tofuGain: {tab_tex}"
        );
        assert!(
            !tab_tex.contains("$\\downarrow$ $\\downarrow$"),
            "must not duplicate direction arrow: {tab_tex}"
        );
        assert!(
            tab_tex.find("\\end{tabular}").unwrap() < tab_tex.find("\\caption{").unwrap(),
            "caption_below must place caption after tabular: {tab_tex}"
        );
        assert!(
            tab_tex.contains("Lower is better across 3 seeds."),
            "{tab_tex}"
        );

        // 4. Composite supports 3 panels and compact nested paradigm contrast!
        let comp3 = render_figure_spec_json(&json!({
            "kind": "composite",
            "panels": [
                {"subcaption": "(a) Overview.", "spec": {"kind": "paradigm_contrast", "prior_title": "Prior", "prior_steps": ["A", "B"], "ours_title": "Ours", "ours_steps": ["A", "C"]}},
                {"subcaption": "Scaling.", "spec": {"kind": "line", "xlabel": "X", "ylabel": "Y", "log_x": true, "series": [{"name": "Ours", "is_ours": true, "points": [[8, 80], [16, 82], [32, 84]]}]}},
                {"subcaption": "Ablation.", "spec": {"kind": "bar", "categories": ["Full", "Base"], "ylabel": "Acc", "series": [{"name": "Acc", "values": [84, 72]}]}}
            ]
        })).unwrap();
        assert!(
            comp3.contains("\\textbf{(c)}"),
            "composite must support 3 panels: {comp3}"
        );
        assert!(
            !comp3.contains("\\textbf{(a)} (a)"),
            "must not duplicate (a) prefix: {comp3}"
        );
        assert!(
            comp3.contains("xtick={8,16,32}"),
            "log_x must emit exact clean data ticks: {comp3}"
        );
    }

    #[test]
    fn concept_hero_contract_rejects_metrics_and_renders_concrete_stages() {
        let valid = json!({
            "kind": "concept_hero",
            "concrete_example": "A café remaking a spilled oat latte",
            "stages": [
                {"short_label": "Order slip", "role": "input"},
                {"short_label": "Steam milk", "role": "process"},
                {"short_label": "Pour espresso", "role": "process"},
                {"short_label": "Oat latte", "role": "output"}
            ]
        });
        let tex = render_figure_spec_json(&valid).unwrap();
        assert!(tex.contains("A café remaking a spilled oat latte"), "{tex}");
        assert!(tex.contains("\\textbf{Order slip}"), "{tex}");
        assert!(tex.contains("\\textbf{Oat latte}"), "{tex}");
        assert!(tex.contains("(n0.south) -- (n1.north)"), "{tex}");

        let mut numeric = valid.clone();
        numeric["stages"][1]["short_label"] = json!("84.2 91.7 73.0");
        let err =
            worked_example_errors(&serde_json::from_value::<WorkedExampleSpec>(numeric).unwrap());
        assert!(
            err.iter().any(|e| e.contains("contains a number")),
            "{err:?}"
        );

        let mut no_example = valid.clone();
        no_example["concrete_example"] = json!("");
        let err = render_figure_spec_json(&no_example).unwrap_err();
        assert!(err.contains("concrete_example"), "{err}");

        let mut bad_role = valid;
        bad_role["stages"][0]["role"] = json!("process");
        let err = render_figure_spec_json(&bad_role).unwrap_err();
        assert!(err.contains("role"), "{err}");
    }

    #[test]
    fn paradigm_contrast_edges_are_axis_aligned() {
        let spec: ParadigmContrastSpec = serde_json::from_value(json!({
            "prior_title": "Prior",
            "prior_steps": ["Input", "Fold", "Drop"],
            "ours_title": "Ours",
            "ours_steps": ["Input", "Fold", "Keep"]
        }))
        .unwrap();
        let tex = render_paradigm_contrast_tex(&spec);
        let mut edges = 0;
        for line in tex.lines().filter(|l| l.contains("\\draw[flowArrow")) {
            edges += 1;
            let pts: Vec<(f64, f64)> = line
                .split('(')
                .skip(1)
                .filter_map(|seg| {
                    let end = seg.find(')')?;
                    let mut it = seg[..end].split(',');
                    Some((
                        it.next()?.trim().parse().ok()?,
                        it.next()?.trim().parse().ok()?,
                    ))
                })
                .collect();
            assert_eq!(pts.len(), 2, "edge must be a two-endpoint path: {line}");
            assert!(
                (pts[0].0 - pts[1].0).abs() < 1e-6 || (pts[0].1 - pts[1].1).abs() < 1e-6,
                "edge must be strictly horizontal or vertical: {line}"
            );
        }
        assert!(edges >= 4, "expected row edges, got {edges}");
        assert!(
            !tex.contains("++("),
            "relative diagonal edges are forbidden"
        );
    }

    #[test]
    fn paradigm_contrast_box_width_tracks_labels_wraps_long_and_never_overlaps() {
        let short: ParadigmContrastSpec = serde_json::from_value(json!({
            "prior_title": "Prior", "prior_steps": ["A", "B"],
            "ours_title": "Ours", "ours_steps": ["C", "D"]
        }))
        .unwrap();
        let long: ParadigmContrastSpec = serde_json::from_value(json!({
            "prior_title": "Prior",
            "prior_steps": [
                "A deliberately long paradigm step label that must wrap across multiple lines",
                "B"
            ],
            "ours_title": "Ours",
            "ours_steps": ["C", "D"]
        }))
        .unwrap();
        let short_tex = render_paradigm_contrast_tex(&short);
        let long_tex = render_paradigm_contrast_tex(&long);
        let boxes = |tex: &str| -> Vec<(f64, f64, f64, f64)> {
            tex.lines()
                .filter(|l| l.contains("text width=") && l.contains(" at ("))
                .filter_map(|l| {
                    let w = l
                        .split("text width=")
                        .nth(1)?
                        .split("cm")
                        .next()?
                        .parse()
                        .ok()?;
                    let h = l
                        .split("minimum height=")
                        .nth(1)?
                        .split("cm")
                        .next()?
                        .parse()
                        .ok()?;
                    let at = l.split(" at (").nth(1)?;
                    let end = at.find(')')?;
                    let mut it = at[..end].split(',');
                    let x = it.next()?.trim().parse().ok()?;
                    let y = it.next()?.trim().parse().ok()?;
                    Some((x, y, w, h))
                })
                .collect()
        };
        let short_b = boxes(&short_tex);
        let long_b = boxes(&long_tex);
        assert_eq!(short_b.len(), 4);
        assert_eq!(long_b.len(), 4);
        assert!(
            long_b[0].2 > short_b[0].2,
            "long label must widen the box: {:?} vs {:?}",
            long_b,
            short_b
        );
        let linebreak: String = ['\\', '\\'].iter().collect();
        assert!(
            long_tex.contains(&linebreak),
            "long label must be wrapped with LaTeX line breaks: {long_tex}"
        );
        for row in [&short_b, &long_b] {
            for i in 0..row.len() {
                for j in (i + 1)..row.len() {
                    let (x0, y0, w0, h0) = row[i];
                    let (x1, y1, w1, h1) = row[j];
                    assert!(
                        (x0 - x1).abs() >= (w0 + w1) * 0.5 - 1e-6
                            || (y0 - y1).abs() >= (h0 + h1) * 0.5 - 1e-6,
                        "boxes overlap: {row:?}"
                    );
                }
            }
        }
    }
}

// ── 9. House-Style Figure Workshop ──────────────────────────────────────

use super::figure_depth_audit::FigureRole;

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

#[cfg(test)]
mod workshop_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn house_style_covers_every_figure_kind_by_role() {
        for kind in FIGURE_KINDS {
            let spec = house_style_spec_for_kind(kind).unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert!(!spec.margins_whitespace.is_empty(), "{kind}");
            assert!(!spec.text_amount_font_size.is_empty(), "{kind}");
            assert!(!spec.palette_style.is_empty(), "{kind}");
            assert!(!spec.layout.is_empty(), "{kind}");
            assert!(!spec.standalone_comprehension.is_empty(), "{kind}");
            for forb in [
                "large_prose_block",
                "caption_dependent_meaning",
                "narrow_panel",
                "top_aligned_panel",
                "cramped_panel",
            ] {
                assert!(
                    spec.forbids.iter().any(|f| f == forb),
                    "{kind} forbids: {:?}",
                    spec.forbids
                );
            }
            let c = &spec.constraints;
            assert_eq!(c.role, spec.role);
            assert!(c.forbid_large_prose_blocks);
            assert!(c.forbid_caption_dependent_meaning);
            assert!(c.forbid_narrow_panels);
            assert!(c.forbid_top_aligned_panels);
            assert!(c.forbid_cramped_panels);
            assert!(c.min_font_pt > 0.0);
            assert!(c.standalone_without_caption);
            let json = serde_json::to_value(&spec).unwrap();
            let back: HouseStyleSpec = serde_json::from_value(json).unwrap();
            assert_eq!(back, spec);
        }
        assert!(house_style_spec_for_kind("not-a-kind").is_err());
    }

    #[test]
    fn workshop_json_is_machine_readable_and_role_specific() {
        let doc = house_style_workshop_json();
        assert_eq!(doc["schema"], "tofu.paper.figure_house_style/v1");
        let roles = doc["roles"].as_array().unwrap();
        assert_eq!(roles.len(), 4);
        let hero = house_style_spec(FigureRole::ConceptHero);
        let chart = house_style_spec(FigureRole::ResultChart);
        assert_eq!(hero.constraints.max_panels_per_row, 1);
        assert!(chart.constraints.max_panels_per_row >= 2);
        assert!(
            hero.constraints.min_panel_width_fraction >= chart.constraints.min_panel_width_fraction
        );
        assert_eq!(figure_role_for_kind("bar"), Some(FigureRole::ResultChart));
        assert_eq!(
            figure_role_for_kind("concept_hero"),
            Some(FigureRole::ConceptHero)
        );
        assert_eq!(
            figure_role_for_kind("architecture_flow"),
            Some(FigureRole::MethodDiagram)
        );
        assert_eq!(figure_role_for_kind("bogus"), None);
    }

    #[test]
    fn canonical_role_hints_map_exactly_and_legacy_kind_aliases_stay_compatible() {
        for (hint, expected) in [
            ("concept_hero", FigureRole::ConceptHero),
            ("method_diagram", FigureRole::MethodDiagram),
            ("result_chart", FigureRole::ResultChart),
            ("other", FigureRole::Other),
            ("  Method_Diagram  ", FigureRole::MethodDiagram),
            // Legacy figure-kind aliases remain accepted with the same mapping.
            ("illustrated_hero", FigureRole::ConceptHero),
            ("architecture_flow", FigureRole::MethodDiagram),
            ("bar", FigureRole::ResultChart),
            ("table", FigureRole::Other),
        ] {
            assert_eq!(
                figure_role_for_kind(hint),
                Some(expected),
                "role hint {hint:?}"
            );
        }
        assert_eq!(figure_role_for_kind("bogus"), None);
        assert_eq!(figure_role_for_kind(""), None);
    }

    #[test]
    fn component_layout_places_centered_rows_and_rejects_forbidden_panels() {
        let comps = vec![
            FigureComponent {
                id: "a".into(),
                kind: "line".into(),
                width_fraction: Some(0.5),
                text: Some("Acc (%)".into()),
            },
            FigureComponent {
                id: "b".into(),
                kind: "bar".into(),
                width_fraction: Some(0.5),
                text: None,
            },
        ];
        let layout = plan_figure_components(FigureRole::ResultChart, &comps, Some(15.8)).unwrap();
        assert_eq!(layout.rows, 1);
        assert_eq!(layout.columns, 2);
        assert_eq!(layout.placements.len(), 2);
        assert_eq!(layout.placements[0].vertical_alignment, "center");
        assert!(
            (layout.placements[0].width_cm + layout.placements[1].width_cm + layout.gutter_cm
                - 15.8)
                .abs()
                < 1e-6
        );
        assert_eq!(
            layout.gutter_cm,
            house_style_constraints(FigureRole::ResultChart).min_panel_gutter_cm
        );

        let four = (0..4)
            .map(|i| FigureComponent {
                id: format!("p{i}"),
                kind: "line".into(),
                width_fraction: None,
                text: None,
            })
            .collect::<Vec<_>>();
        let grid = plan_figure_components(FigureRole::ResultChart, &four, None).unwrap();
        assert_eq!((grid.rows, grid.columns), (1, 4));
        for p in &grid.placements {
            assert!(
                p.width_fraction
                    >= house_style_constraints(FigureRole::ResultChart).min_panel_width_fraction
            );
            assert_eq!(p.vertical_alignment, "center");
        }

        // Narrow panel, oversized prose block, unknown kind and empty layout are refused.
        let narrow = vec![FigureComponent {
            id: "a".into(),
            kind: "line".into(),
            width_fraction: Some(0.10),
            text: None,
        }];
        assert!(
            plan_figure_components(FigureRole::ResultChart, &narrow, None)
                .unwrap_err()
                .contains("narrow_panel")
        );
        let prose = vec![FigureComponent {
            id: "a".into(),
            kind: "line".into(),
            width_fraction: None,
            text: Some("x".repeat(400)),
        }];
        assert!(
            plan_figure_components(FigureRole::ResultChart, &prose, None)
                .unwrap_err()
                .contains("large_prose_block")
        );
        let unknown = vec![FigureComponent {
            id: "a".into(),
            kind: "bogus".into(),
            width_fraction: None,
            text: None,
        }];
        assert!(plan_figure_components(FigureRole::ResultChart, &unknown, None).is_err());
        assert!(plan_figure_components(FigureRole::ResultChart, &[], None).is_err());
    }

    #[test]
    fn generate_figure_assets_emits_standalone_document_and_preamble() {
        let spec = json!({
            "kind": "line",
            "xlabel": "Context (K)",
            "ylabel": "Acc (%)",
            "series": [{"name": "Ours", "is_ours": true, "points": [{"x": 8, "y": 84.4}]}]
        });
        let asset = generate_figure_assets("line", &spec, Some(PalettePreset::OkabeIto), Some(9.0))
            .unwrap();
        assert_eq!(asset.kind, "line");
        assert_eq!(asset.palette, PalettePreset::OkabeIto);
        assert_eq!(asset.width_cm, 9.0);
        assert!(asset.tex.contains("\\begin{tikzpicture}"), "{}", asset.tex);
        assert!(asset
            .standalone_tex
            .contains("\\documentclass[border=5pt]{standalone}"));
        assert!(asset
            .standalone_tex
            .contains("\\definecolor{tofuPrimary}{HTML}{0072B2}"));
        assert!(asset.preamble.contains("pgfplots"));
        assert!(generate_figure_assets("bogus", &spec, None, None).is_err());
        assert!(generate_figure_assets("line", &json!({"kind": "line"}), None, None).is_err());
    }

    #[test]
    fn t2i_hybrid_archetypes_emit_vector_overlays_and_extract_graphic_paths() {
        let hero_spec = json!({
            "kind": "illustrated_hero",
            "headline": "Selective KV Routing Under Long Contexts",
            "image_path": "figs/plates/hero_plate.png",
            "panel_label": "(a) Geometric Intuition",
            "callouts": [
                {"x": 0.25, "y": 0.7, "label": "Anchor Tokens", "direction": "left", "tone": "accent"},
                {"x": 0.78, "y": 0.35, "label": "Sparse Eviction", "direction": "right", "tone": "primary"}
            ],
            "mechanism_steps": [
                {"title": "Score", "subtitle": "$s_i = q^\\top k_i$", "role": "input"},
                {"title": "Route", "subtitle": "Top-$k$ sparse gate", "role": "novel"},
                {"title": "Attend", "subtitle": "Exact value gather", "role": "invariant"}
            ],
            "key_insight": "Preserves needle recall at 8x lower KV footprint"
        });
        let hero_tex = render_figure_spec_json(&hero_spec).unwrap();
        assert!(hero_tex.contains("\\includegraphics"));
        assert!(hero_tex.contains("figs/plates/hero_plate.png"));
        assert!(hero_tex.contains("Anchor Tokens"));
        assert!(hero_tex.contains("Sparse Eviction"));
        assert_eq!(
            extract_includegraphics_paths(&hero_tex),
            vec!["figs/plates/hero_plate.png".to_string()]
        );

        let contrast_spec = json!({
            "kind": "illustrated_contrast",
            "prior_title": "(a) Uniform Quantization",
            "prior_image_path": "figs/plates/prior_plate.png",
            "prior_verdict": "Outlier channels collapse precision",
            "ours_title": "(b) Decoupled Master Scale",
            "ours_image_path": "figs/plates/ours_plate.png",
            "ours_verdict": "Zero drift across 10k updates",
            "bridge_label": "Causal Fix"
        });
        let contrast_tex = render_figure_spec_json(&contrast_spec).unwrap();
        assert_eq!(
            extract_includegraphics_paths(&contrast_tex),
            vec![
                "figs/plates/prior_plate.png".to_string(),
                "figs/plates/ours_plate.png".to_string(),
            ]
        );

        let annotated_spec = json!({
            "kind": "annotated_graphic",
            "image_path": "figs/plates/mech.png",
            "title": "Rounding Threshold",
            "highlights": [{"x1": 0.1, "y1": 0.2, "x2": 0.6, "y2": 0.8, "label": "Stall Zone", "tone": "warn"}],
            "callouts": [{"x": 0.35, "y": 0.5, "label": "$|\\Delta w| < \\epsilon/2$", "direction": "up"}]
        });
        let annotated_tex = render_figure_spec_json(&annotated_spec).unwrap();
        assert!(annotated_tex.contains("figs/plates/mech.png"));
        assert!(annotated_tex.contains("Stall Zone"));
        assert_eq!(
            figure_role_for_kind("illustrated_hero"),
            Some(FigureRole::ConceptHero)
        );
        assert_eq!(
            figure_role_for_kind("illustrated_contrast"),
            Some(FigureRole::MethodDiagram)
        );
        assert_eq!(
            figure_role_for_kind("annotated_graphic"),
            Some(FigureRole::MethodDiagram)
        );

        let prompt = build_t2i_illustration_prompt(
            "sparse attention routing",
            "geometric token routing beams converging through a sparse prism",
            PalettePreset::OkabeIto,
            Some("isometric"),
        );
        assert!(prompt.contains("ZERO text"), "{prompt}");
        assert!(prompt.contains("#0072B2"), "{prompt}");
        assert!(prompt.contains("#FFFFFF"), "{prompt}");
    }
}
