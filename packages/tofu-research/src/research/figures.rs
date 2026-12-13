//! Publication-grade pure-vector LaTeX/TikZ/pgfplots figure, architecture diagram,
//! and `booktabs` table engine for CCF-A main-conference papers.
//!
//! Empirically grounded in 127 high-citation CCF-A LaTeX source trees
//! (`docs/CCFA_CORPUS_ANALYSIS.md`):
//! - 92.1% vector PDF/TikZ figures, 96.1% `booktabs`, 48.8% uncertainty bands/±,
//!   44.9% `\cmidrule` grouped headers, 30.7% bold-best/underline-second ranking.
//! - Muted, colorblind-safe editorial palettes (ViT / SAM / DINOv2 / Okabe-Ito).
//! - Deterministic collision-free layout math for Figure 1 architecture &
//!   paradigm-contrast TikZ diagrams (zero LLM raw-coordinate overlap bugs).
//! - Zero Python / matplotlib dependency; compiles natively with `pdflatex`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// Escape prose/label text safely for LaTeX outside math mode.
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
            c => out.push(c),
        }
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
    /// (distilled from ViT, SAM, DINOv2, and top NeurIPS/ICLR/CVPR aesthetics).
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
            ("tofuTintGray", "F4F5F7"),
            ("tofuBorder", "CBD3DC"),
            ("tofuInk", "1F2933"),
            ("tofuMuted", "64748B"),
            ("tofuGain", "217346"),
            ("tofuLoss", "B83B3B"),
            ("tofuCiteBlue", "0071BC"),
        ] {
            lines.push(format!("\\definecolor{{{name}}}{{HTML}}{{{hex}}}"));
        }
        lines.join("\n")
    }
}

/// Required LaTeX preamble additions to render all ToFu vector figures & tables cleanly.
pub fn figure_preamble_packages(palette: PalettePreset) -> String {
    format!(
        "\\usepackage{{booktabs}}\n\
         \\usepackage{{multirow}}\n\
         \\usepackage{{colortbl}}\n\
         \\usepackage[table,dvipsnames]{{xcolor}}\n\
         \\usepackage{{tikz}}\n\
         \\usetikzlibrary{{arrows.meta,positioning,fit,backgrounds,shapes.geometric,calc,patterns,decorations.pathreplacing}}\n\
         \\usepackage{{pgfplots}}\n\
         \\usepgfplotslibrary{{groupplots,fillbetween}}\n\
         \\pgfplotsset{{compat=1.18}}\n\
         {}\n",
        palette.preamble_colors()
    )
}

/// Wrap any `tikzpicture` body in a self-contained `\documentclass[border=4pt]{standalone}`
/// file so it compiles independently into a tight cropped vector PDF (and PNG preview).
pub fn wrap_standalone_tex(tikz_body: &str, palette: PalettePreset) -> String {
    format!(
        "\\documentclass[border=5pt]{{standalone}}\n\
         \\usepackage[T1]{{fontenc}}\n\
         \\usepackage[utf8]{{inputenc}}\n\
         \\usepackage{{amsmath,amssymb}}\n\
         \\usepackage{{helvet}}\n\
         {}\
         \\begin{{document}}\n\
         {}\n\
         \\end{{document}}\n",
        figure_preamble_packages(palette),
        tikz_body.trim()
    )
}

// ── 1. Multi-Series Line & Scaling Curve Chart ───────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinePoint {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub err: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineSeries {
    pub name: String,
    pub points: Vec<LinePoint>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub dashed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LineChartSpec {
    pub xlabel: String,
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub log_x: bool,
    #[serde(default)]
    pub reference_line: Option<(String, f64)>,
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
/// translucent confidence bands (`fill between`), horizontal baseline ceiling, and
/// top-centered borderless horizontal legend.
pub fn render_line_chart_tex(spec: &LineChartSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(4.5);

    // Order `Ours` first for color 0 (tofuPrimary) while keeping legend clean.
    let mut ordered: Vec<(usize, &LineSeries)> = spec.series.iter().enumerate().collect();
    ordered.sort_by_key(|(idx, s)| (!s.is_ours, *idx));

    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    for (_, s) in &ordered {
        for p in &s.points {
            if p.x.is_finite() {
                x_min = x_min.min(p.x);
                x_max = x_max.max(p.x);
            }
        }
    }

    let mut axis_opts = vec![
        "scale only axis".to_string(),
        format!("width={:.2}cm", width),
        format!("height={:.2}cm", height),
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
        format!("xlabel={{{}}}", tex_escape(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape(&spec.ylabel)),
        "enlarge x limits=0.05".to_string(),
        "enlarge y limits=0.10".to_string(),
    ];
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape(title)));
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
            format!("\\textbf{{{}}}", tex_escape(&s.name))
        } else {
            tex_escape(&s.name)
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
                tex_escape(ref_label)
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarDatum {
    pub y: f64,
    #[serde(default)]
    pub err: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarSeries {
    pub name: String,
    pub values: Vec<BarDatum>,
    #[serde(default)]
    pub is_ours: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarChartSpec {
    pub categories: Vec<String>,
    pub ylabel: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub ymin: Option<f64>,
    #[serde(default)]
    pub reference_line: Option<(String, f64)>,
    pub series: Vec<BarSeries>,
    #[serde(default)]
    pub show_values: bool,
    #[serde(default)]
    pub width_cm: Option<f64>,
    #[serde(default)]
    pub height_cm: Option<f64>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a publication-grade grouped or ablation bar chart with error bars,
/// clean top legend, non-clipping value labels, and visual distinction for `Ours`.
pub fn render_bar_chart_tex(spec: &BarChartSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let n_cats = spec.categories.len().max(1);
    let n_series = spec.series.len().max(1);
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(4.6);

    let bar_w_pt = if n_series == 1 {
        (140.0 / (n_cats as f64)).clamp(11.0, 22.0)
    } else {
        (125.0 / ((n_cats * n_series) as f64)).clamp(7.0, 12.5)
    };
    let rotate = if spec.categories.iter().any(|c| c.len() > 11) {
        ", rotate=16, anchor=east"
    } else {
        ""
    };

    let sym_coords: Vec<String> = spec.categories.iter().map(|c| tex_escape(c)).collect();
    let mut axis_opts = vec![
        format!("ybar={}pt", if n_series > 1 { "2" } else { "0" }),
        format!("bar width={bar_w_pt:.1}pt"),
        "scale only axis".to_string(),
        format!("width={width:.2}cm"),
        format!("height={height:.2}cm"),
        format!(
            "enlarge x limits={:.2}",
            if n_cats <= 3 { 0.28 } else { 0.16 }
        ),
        format!(
            "enlarge y limits={{upper, value={}}}",
            if spec.show_values { "0.22" } else { "0.14" }
        ),
        "axis x line*=bottom".to_string(),
        "axis y line*=left".to_string(),
        "axis line style={tofuInk!85, line width=0.7pt}".to_string(),
        "ymajorgrids=true".to_string(),
        "grid style={dashed, tofuBorder!80, line width=0.45pt}".to_string(),
        "tick align=outside".to_string(),
        "major x tick style=transparent".to_string(),
        format!("x tick label style={{font=\\footnotesize, color=tofuInk{rotate}}}"),
        "y tick label style={font=\\footnotesize, color=tofuInk}".to_string(),
        "label style={font=\\small, color=tofuInk}".to_string(),
        format!("ylabel={{{}}}", tex_escape(&spec.ylabel)),
        format!("symbolic x coords={{{}}}", sym_coords.join(",")),
        "xtick=data".to_string(),
    ];
    if let Some(ymin) = spec.ymin {
        axis_opts.push(format!("ymin={}", fmt_num(ymin, 3)));
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape(title)));
        axis_opts
            .push("title style={font=\\small\\bfseries, color=tofuInk, yshift=4pt}".to_string());
    }
    if spec.show_values {
        axis_opts.push("nodes near coords".to_string());
        axis_opts.push("nodes near coords align={vertical}".to_string());
        axis_opts.push(
            "every node near coord/.append style={font=\\scriptsize, color=tofuInk, yshift=5pt, fill=white, fill opacity=0.82, text opacity=1, inner sep=0.8pt, rounded corners=1pt}"
                .to_string(),
        );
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
        let coords: Vec<String> = spec
            .categories
            .iter()
            .zip(s.values.iter())
            .filter(|(_, d)| d.y.is_finite())
            .map(|(cat, d)| {
                let c = tex_escape(cat);
                if has_err {
                    let e = d.err.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
                    format!("({c},{}) +- (0,{})", fmt_num(d.y, 3), fmt_num(e, 3))
                } else {
                    format!("({c},{})", fmt_num(d.y, 3))
                }
            })
            .collect();
        let err_opts = if has_err {
            ", error bars/.cd, y dir=both, y explicit, error bar style={line width=0.7pt, color=tofuInk!85}"
        } else {
            ""
        };
        let mut block = format!(
            "\\addplot[fill={color}!{fill_pct}, draw={color}, line width={border_lw}, rounded corners=1.2pt{err_opts}] coordinates {{\n  {}\n}};",
            coords.join(" ")
        );
        if show_legend {
            let lbl = if s.is_ours {
                format!("\\textbf{{{}}}", tex_escape(&s.name))
            } else {
                tex_escape(&s.name)
            };
            block.push_str(&format!("\n\\addlegendentry{{{lbl}}}"));
        }
        plots.push(block);
    }

    if let Some((ref_lbl, ref_y)) = &spec.reference_line {
        if let (Some(first), Some(last)) = (sym_coords.first(), sym_coords.last()) {
            plots.push(format!(
                "\\draw[tofuMuted, dashed, line width=1.0pt] ({{rel axis cs:0,0}} |- {{axis cs:{first},{}}}) -- ({{rel axis cs:1,0}} |- {{axis cs:{last},{}}}) node[pos=0.99, above left, font=\\scriptsize, color=tofuMuted, fill=white, fill opacity=0.82, text opacity=1, inner sep=1pt] {{{}}};",
                fmt_num(*ref_y, 3),
                fmt_num(*ref_y, 3),
                tex_escape(ref_lbl)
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

/// Render a GQA-style direct-labeled Pareto frontier plot (cost vs quality)
/// with automatic non-dominated frontier curve and `"Better"` directional cue.
pub fn render_pareto_plot_tex(spec: &ParetoPlotSpec) -> String {
    let palette = PalettePreset::from_name(spec.palette.as_deref());
    let colors = palette.series_colors();
    let width = spec.width_cm.unwrap_or(6.4);
    let height = spec.height_cm.unwrap_or(4.7);

    let lower_x = spec.lower_cost_better;
    let higher_y = spec.higher_score_better;

    // Compute Pareto frontier points (non-dominated).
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
        format!("xlabel={{{}}}", tex_escape(&spec.xlabel)),
        format!("ylabel={{{}}}", tex_escape(&spec.ylabel)),
    ];
    if spec.log_x {
        axis_opts.push("xmode=log".to_string());
    }
    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        axis_opts.push(format!("title={{{}}}", tex_escape(title)));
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

    // Compute normalized [0,1]x[0,1] data coordinates for deterministic 2D label collision avoidance.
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
    // Account for enlarge limits (0.14 on x, 0.18 on y).
    let x_lo = xmin_raw - 0.14 * x_span;
    let x_hi = xmax_raw + 0.14 * x_span;
    let y_lo = ymin_raw - 0.18 * y_span;
    let y_hi = ymax_raw + 0.18 * y_span;
    let norm_x = |c: f64| (to_x(c) - x_lo) / (x_hi - x_lo);
    let norm_y = |s: f64| (s - y_lo) / (y_hi - y_lo);

    // Subtle "Better" directional badge in the preferred corner — reserve its box first.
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

    // Occupied rectangles (x0, y0, x1, y1) in normalized plot coordinates.
    let mut occupied: Vec<(f64, f64, f64, f64)> = vec![badge_box];
    for p in &valid {
        let px = norm_x(p.cost);
        let py = norm_y(p.score);
        occupied.push((px - 0.032, py - 0.042, px + 0.032, py + 0.042));
    }

    let boxes_overlap = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| -> f64 {
        let ix = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
        let iy = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
        ix * iy
    };

    // Group baselines by family for cohesive coloring; place `Ours` labels first.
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
        ("west", 5.5, 0.0, 1, 0, false),
        ("east", -5.5, 0.0, -1, 0, false),
        ("south", 0.0, 5.5, 0, 1, false),
        ("north", 0.0, -5.5, 0, -1, false),
        ("south west", 4.5, 4.5, 1, 1, false),
        ("north west", 4.5, -4.5, 1, -1, false),
        ("south east", -4.5, 4.5, -1, 1, false),
        ("north east", -4.5, -4.5, -1, -1, false),
        ("north west", 8.0, -11.0, 1, -1, true),
        ("south west", 8.0, 11.0, 1, 1, true),
        ("north east", -8.0, -11.0, -1, -1, true),
        ("south east", -8.0, 11.0, -1, 1, true),
        ("north", 0.0, -14.0, 0, -1, true),
        ("south", 0.0, 14.0, 0, 1, true),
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
        let char_w_cm = if p.is_ours { 0.145 } else { 0.132 };
        let lw = ((p.label.chars().count() as f64) * char_w_cm + 0.18) / width;
        let lh = 0.42 / height;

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
            let mut penalty = (c_rank as f64) * 0.0005 + if leader { 0.02 } else { 0.0 };
            for &occ in &occupied {
                penalty += 25.0 * boxes_overlap(cand_box, occ);
            }
            if bx0 < 0.01 {
                penalty += (0.01 - bx0) * 6.0;
            }
            if bx1 > 0.99 {
                penalty += (bx1 - 0.99) * 6.0;
            }
            if by0 < 0.01 {
                penalty += (0.01 - by0) * 6.0;
            }
            if by1 > 0.99 {
                penalty += (by1 - 0.99) * 6.0;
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
            format!("\\textbf{{{}}}", tex_escape(&p.label))
        } else {
            tex_escape(&p.label)
        };
        let text_color = if p.is_ours { "tofuPrimary" } else { "tofuInk" };
        let node_id = format!("plbl{idx}");
        body.push(format!(
            "\\node[anchor={anc}, xshift={xs_pt:.1}pt, yshift={ys_pt:.1}pt, font=\\scriptsize, color={text_color}, fill=white, fill opacity=0.80, text opacity=1, inner sep=1.2pt, rounded corners=1pt] ({node_id}) at (axis cs:{},{}) {{{text}}};",
            fmt_num(p.cost, 4),
            fmt_num(p.score, 4)
        ));
        if leader {
            body.push(format!(
                "\\draw[tofuMuted!70, line width=0.45pt] (axis cs:{},{}) -- ({node_id});",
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

// ── 4. Multi-Panel Side-by-Side Groupplot (CoT-style) ────────────────────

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
/// top-centered horizontal legend (the dominant NeurIPS/ICML/ICLR multi-panel idiom).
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

    // Collect unified series ordering across all panels (`Ours` first).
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
           enlarge x limits=0.06, enlarge y limits=0.10,\n\
         ]\n"
    ));

    for (pidx, panel) in spec.panels.iter().take(n).enumerate() {
        let mut opts = vec![
            format!("xlabel={{{}}}", tex_escape(&panel.xlabel)),
            format!("ylabel={{{}}}", tex_escape(&panel.ylabel)),
        ];
        if let Some(title) = panel.title.as_deref().filter(|s| !s.trim().is_empty()) {
            opts.push(format!("title={{{}}}", tex_escape(title)));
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
        for (rank, (sname, is_ours)) in series_meta.iter().enumerate() {
            let Some(s) = panel.series.iter().find(|cand| &cand.name == sname) else {
                continue;
            };
            let color = colors[rank % colors.len()].0;
            let mark = SERIES_MARKS[rank % SERIES_MARKS.len()];
            let lw = if *is_ours { "1.7pt" } else { "1.1pt" };
            let ms = if *is_ours { "2.1pt" } else { "1.6pt" };
            let coords: Vec<String> = s
                .points
                .iter()
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(|p| format!("({},{})", fmt_num(p.x, 4), fmt_num(p.y, 4)))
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
                    format!("\\textbf{{{}}}", tex_escape(sname))
                } else {
                    tex_escape(sname)
                };
                out.push_str(&format!("\\addlegendentry{{{lbl}}}\n"));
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

// ── 5. Sensitivity / Ablation Heatmap Matrix (GraphRAG-style) ────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatmapSpec {
    pub title: Option<String>,
    pub row_labels: Vec<String>,
    pub col_labels: Vec<String>,
    pub values: Vec<Vec<f64>>,
    #[serde(default)]
    pub highlight_row: Option<usize>,
    #[serde(default)]
    pub decimals: Option<usize>,
    #[serde(default)]
    pub palette: Option<String>,
}

/// Render a crisp pure-TikZ sensitivity/pairwise heatmap matrix with perceptual
/// tint scaling and automatic dark/white text contrast.
pub fn render_heatmap_tex(spec: &HeatmapSpec) -> String {
    let decimals = spec.decimals.unwrap_or(1);
    let mut vmin = f64::INFINITY;
    let mut vmax = f64::NEG_INFINITY;
    for row in &spec.values {
        for &v in row {
            if v.is_finite() {
                vmin = vmin.min(v);
                vmax = vmax.max(v);
            }
        }
    }
    if !vmin.is_finite() || !vmax.is_finite() {
        return String::new();
    }
    let span = (vmax - vmin).max(1e-9);
    let cell_w = 1.32_f64;
    let cell_h = 0.68_f64;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n  cell/.style={rectangle, minimum width=1.26cm, minimum height=0.64cm, draw=white, line width=0.8pt, inner sep=0pt, font=\\footnotesize}\n]\n");

    for (cidx, col) in spec.col_labels.iter().enumerate() {
        let x = (cidx as f64) * cell_w;
        out.push_str(&format!(
            "\\node[font=\\footnotesize\\bfseries, color=tofuInk, anchor=south] at ({x:.2}, 0.42) {{{}}};\n",
            tex_escape(col)
        ));
    }

    for (ridx, row) in spec.values.iter().enumerate() {
        let y = -(ridx as f64) * cell_h;
        let is_hl = spec.highlight_row == Some(ridx);
        if let Some(rlbl) = spec.row_labels.get(ridx) {
            let lbl = if is_hl {
                format!("\\textbf{{{}}}", tex_escape(rlbl))
            } else {
                tex_escape(rlbl)
            };
            let rcol = if is_hl { "tofuPrimary" } else { "tofuInk" };
            out.push_str(&format!(
                "\\node[font=\\footnotesize, color={rcol}, anchor=east] at (-0.76, {y:.2}) {{{lbl}}};\n"
            ));
        }
        for (cidx, &v) in row.iter().enumerate() {
            let x = (cidx as f64) * cell_w;
            let norm = ((v - vmin) / span).clamp(0.0, 1.0);
            let pct = (12.0 + norm * 83.0).round() as i64;
            let text_col = if pct >= 58 { "white" } else { "tofuInk" };
            let txt = if is_hl {
                format!("\\textbf{{{}}}", fmt_num(v, decimals))
            } else {
                fmt_num(v, decimals)
            };
            out.push_str(&format!(
                "\\node[cell, fill=tofuPrimary!{pct}!tofuTintGray, text={text_col}] at ({x:.2}, {y:.2}) {{{txt}}};\n"
            ));
        }
    }

    if let Some(title) = spec.title.as_deref().filter(|s| !s.trim().is_empty()) {
        let mid_x = ((spec.col_labels.len().saturating_sub(1)) as f64) * cell_w * 0.5;
        let bot_y = -((spec.values.len()) as f64) * cell_h - 0.15;
        out.push_str(&format!(
            "\\node[font=\\small\\bfseries, color=tofuInk, anchor=north] at ({mid_x:.2}, {bot_y:.2}) {{{}}};\n",
            tex_escape(title)
        ));
    }
    out.push_str("\\end{tikzpicture}");
    out
}

// ── 6. Deterministic Collision-Free Figure 1 Architecture Diagram Engine ─

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagramBlock {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Semantic role: `input` | `frozen` | `novel` | `invariant` | `output` | `failure`
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParadigmContrastSpec {
    pub prior_title: String,
    pub prior_steps: Vec<DiagramBlock>,
    pub failure_callout: String,
    pub ours_title: String,
    pub ours_steps: Vec<DiagramBlock>,
    pub invariant_callout: String,
    #[serde(default)]
    pub palette: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineStage {
    pub stage_name: String,
    pub blocks: Vec<DiagramBlock>,
    #[serde(default)]
    pub edge_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedPipelineSpec {
    pub stages: Vec<PipelineStage>,
    #[serde(default)]
    pub residual_skip: Option<(usize, usize, String)>,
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
    let title = tex_escape(&b.title);
    match b
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sub) => format!(
            "\\textbf{{{title}}}\\\\[1.5pt]{{\\scriptsize\\color{{tofuMuted}}{}}}",
            tex_escape(sub)
        ),
        None => format!("\\textbf{{{title}}}"),
    }
}

/// Shared clean TikZ node/arrow stylesheet inspired by SD3 (`2403.03206`),
/// GraphRAG (`2404.16130`), and SimCLR (`2002.05709`).
fn diagram_tikz_styles() -> &'static str {
    "  >=Stealth,\n\
       font=\\sffamily\\footnotesize,\n\
       baseNode/.style={rectangle, rounded corners=4pt, align=center, inner xsep=7pt, inner ysep=6pt, minimum height=1.35cm, line width=0.8pt, text=tofuInk},\n\
       ioNode/.style={baseNode, fill=tofuTintGray, draw=tofuSlate!75},\n\
       frozenNode/.style={baseNode, fill=white, draw=tofuSlate!80, dashed},\n\
       novelNode/.style={baseNode, fill=tofuTintBlue, draw=tofuPrimary, line width=1.0pt},\n\
       invNode/.style={baseNode, fill=tofuTintTeal, draw=tofuTeal, line width=1.0pt},\n\
       failNode/.style={baseNode, fill=tofuTintCoral, draw=tofuAccent, line width=1.0pt},\n\
       flowArrow/.style={->, line width=0.95pt, color=tofuInk!80, shorten >=2pt, shorten <=2pt},\n\
       skipArrow/.style={->, line width=0.95pt, densely dashed, color=tofuPrimary, shorten >=2pt, shorten <=2pt},\n\
       badgeFail/.style={rectangle, rounded corners=3pt, fill=tofuTintCoral, draw=tofuAccent!80, text=tofuAccent, font=\\sffamily\\scriptsize\\bfseries, inner xsep=6pt, inner ysep=3pt},\n\
       badgeInv/.style={rectangle, rounded corners=3pt, fill=tofuTintTeal, draw=tofuTeal!85, text=tofuTeal, font=\\sffamily\\scriptsize\\bfseries, inner xsep=6pt, inner ysep=3pt}"
}

/// Render a guaranteed-collision-free two-row Figure 1 Paradigm-Contrast TikZ diagram:
/// Top band: `(a) Prior Paradigm` with coral failure callout;
/// Bottom band: `(b) Proposed Method (Ours)` with emerald invariant callout.
pub fn render_paradigm_contrast_tex(spec: &ParadigmContrastSpec) -> String {
    let n_prior = spec.prior_steps.len().clamp(2, 5);
    let n_ours = spec.ours_steps.len().clamp(2, 5);
    let n_cols = n_prior.max(n_ours);
    let box_w = match n_cols {
        2 => 4.2,
        3 => 3.6,
        4 => 2.95,
        _ => 2.45,
    };
    let step_x = box_w + 0.95;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    // Top row: Prior paradigm (y = 0.0)
    let mut prior_names = Vec::new();
    for (i, b) in spec.prior_steps.iter().take(n_prior).enumerate() {
        let x = (i as f64) * step_x;
        let style = if b.role.is_some() {
            role_style(b.role.as_deref())
        } else if i + 1 == n_prior {
            "failNode"
        } else {
            "frozenNode"
        };
        let name = format!("p{i}");
        out.push_str(&format!(
            "  \\node[{style}, text width={bw:.2}cm] ({name}) at ({x:.2}, 0) {{{}}};\n",
            format_block_label(b),
            bw = box_w - 0.35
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
        tex_escape(&spec.prior_title)
    } else {
        format!("(a) {}", tex_escape(&spec.prior_title))
    };
    let p_mid_x = ((n_prior - 1) as f64) * step_x * 0.5;
    out.push_str(&format!(
        "  \\node[badgeFail] (pbadge) at ({p_mid_x:.2}, -1.24) {{{}}};\n",
        tex_escape(&spec.failure_callout)
    ));
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, color=tofuAccent, anchor=west] (ptitle) at ({:.2}, 1.12) {{{prior_heading}}};\n",
        -box_w * 0.5
    ));

    // Bottom row: Proposed method (y = -3.70)
    let y_ours = -3.70_f64;
    let mut ours_names = Vec::new();
    for (i, b) in spec.ours_steps.iter().take(n_ours).enumerate() {
        let x = (i as f64) * step_x;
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
            "  \\node[{style}, text width={bw:.2}cm] ({name}) at ({x:.2}, {y_ours:.2}) {{{}}};\n",
            format_block_label(b),
            bw = box_w - 0.35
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
        tex_escape(&spec.ours_title)
    } else {
        format!("(b) {}", tex_escape(&spec.ours_title))
    };
    let o_mid_x = ((n_ours - 1) as f64) * step_x * 0.5;
    out.push_str(&format!(
        "  \\node[badgeInv] (obadge) at ({o_mid_x:.2}, {:.2}) {{{}}};\n",
        y_ours - 1.24,
        tex_escape(&spec.invariant_callout)
    ));
    out.push_str(&format!(
        "  \\node[font=\\sffamily\\small\\bfseries, color=tofuPrimary, anchor=west] (otitle) at ({:.2}, {:.2}) {{{ours_heading}}};\n",
        -box_w * 0.5,
        y_ours + 1.12
    ));

    // Background containers using `fit` so padding is always crisp and exact.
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
/// optional overhead residual skip arc, and bottom semantic legend.
pub fn render_staged_pipeline_tex(spec: &StagedPipelineSpec) -> String {
    let n_stages = spec.stages.len().clamp(1, 5);
    let col_w = match n_stages {
        1..=3 => 3.55,
        4 => 2.95,
        _ => 2.45,
    };
    let step_x = col_w + 2.25;
    let row_gap = 1.92_f64;

    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}[\n");
    out.push_str(diagram_tikz_styles());
    out.push_str("\n]\n");

    let mut stage_fit_lists: Vec<(String, String)> = Vec::new();
    let mut stage_anchors: Vec<String> = Vec::new();
    let mut min_y = 0.0_f64;

    for (sidx, stage) in spec.stages.iter().take(n_stages).enumerate() {
        let x = (sidx as f64) * step_x;
        let mut node_refs = Vec::new();
        let n_blocks = stage.blocks.len().max(1);
        for (bidx, b) in stage.blocks.iter().enumerate() {
            // Center blocks vertically around y = 0
            let y = ((n_blocks as f64 - 1.0) * 0.5 - (bidx as f64)) * row_gap;
            min_y = min_y.min(y);
            let nid = format!("s{sidx}b{bidx}");
            let style = role_style(b.role.as_deref());
            out.push_str(&format!(
                "  \\node[{style}, text width={bw:.2}cm] ({nid}) at ({x:.2}, {y:.2}) {{{}}};\n",
                format_block_label(b),
                bw = col_w - 0.35
            ));
            node_refs.push(format!("({nid})"));
            if bidx > 0 {
                out.push_str(&format!(
                    "  \\draw[flowArrow] (s{sidx}b{}.south) -- ({nid}.north);\n",
                    bidx - 1
                ));
            }
        }
        let top_y = ((n_blocks as f64 - 1.0) * 0.5) * row_gap + 1.18;
        let hdr = format!("sh{sidx}");
        out.push_str(&format!(
            "  \\node[font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary, anchor=center] ({hdr}) at ({x:.2}, {top_y:.2}) {{{}}};\n",
            tex_escape(&stage.stage_name)
        ));
        node_refs.push(format!("({hdr})"));
        let box_id = format!("stagebox{sidx}");
        stage_fit_lists.push((box_id.clone(), node_refs.join(" ")));
        stage_anchors.push(box_id);
    }

    // Background stage containers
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

    // Inter-stage arrows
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
                tex_escape(el),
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

    // Optional overhead residual / feedback skip connection
    if let Some((from_idx, to_idx, ref skip_label)) = spec.residual_skip {
        if from_idx < stage_anchors.len() && to_idx < stage_anchors.len() && from_idx != to_idx {
            let from_box = &stage_anchors[from_idx];
            let to_box = &stage_anchors[to_idx];
            out.push_str(&format!(
                "  \\draw[skipArrow] ({from_box}.north) -- ++(0, 0.52) -| node[pos=0.25, above, font=\\sffamily\\scriptsize\\bfseries, color=tofuPrimary] {{{}}} ({to_box}.north);\n",
                tex_escape(skip_label)
            ));
        }
    }

    // Optional bottom legend
    if spec.show_legend {
        let mid_x = ((n_stages.saturating_sub(1)) as f64) * step_x * 0.5;
        let ly = min_y - 1.52;
        out.push_str(&format!(
            "  \\node[anchor=north, font=\\sffamily\\scriptsize, color=tofuInk] at ({mid_x:.2}, {ly:.2}) {{\\tikz\\draw[fill=tofuTintGray, draw=tofuSlate!75, rounded corners=1.5pt] (0,0) rectangle (0.32,0.18);\\,Input/Output \\quad \\tikz\\draw[fill=white, draw=tofuSlate!80, dashed, rounded corners=1.5pt] (0,0) rectangle (0.32,0.18);\\,Frozen/Baseline \\quad \\tikz\\draw[fill=tofuTintBlue, draw=tofuPrimary, rounded corners=1.5pt] (0,0) rectangle (0.32,0.18);\\,Proposed Module \\quad \\tikz\\draw[fill=tofuTintTeal, draw=tofuTeal, rounded corners=1.5pt] (0,0) rectangle (0.32,0.18);\\,Invariant/Guarantee}};\n"
        ));
    }

    out.push_str("\\end{tikzpicture}");
    out
}

// ── 7. Publication-Grade `booktabs` LaTeX Table Engine ───────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableColumn {
    pub name: String,
    /// `Some(true)` -> `$\uparrow$`, `Some(false)` -> `$\downarrow$`, `None` -> no arrow.
    #[serde(default)]
    pub higher_is_better: Option<bool>,
    #[serde(default)]
    pub decimals: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnGroup {
    pub title: String,
    pub span: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableRow {
    pub method: String,
    #[serde(default)]
    pub citation: Option<String>,
    #[serde(default)]
    pub is_ours: bool,
    #[serde(default)]
    pub rule_before: bool,
    pub cells: Vec<TableCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSpec {
    pub caption: String,
    pub label: String,
    #[serde(default)]
    pub wide: bool,
    #[serde(default)]
    pub column_groups: Vec<ColumnGroup>,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<TableRow>,
}

/// Render a publication-grade CCF-A `booktabs` table:
/// - Zero vertical lines, crisp `\toprule`/`\cmidrule(lr)`/`\midrule`/`\bottomrule`
/// - Automatic bold-best (`\textbf{}`) & underline-second (`\underline{}`) per column
/// - Compact `$\pm$` uncertainty & optional colored delta tags
/// - Subtle `\rowcolor{tofuTintBlue}` highlight on `Ours` rows
/// - Automatic `\resizebox{\linewidth}{!}` safety wrapper on wide tables
pub fn render_booktabs_table_tex(spec: &TableSpec) -> String {
    let n_cols = spec.columns.len();
    if n_cols == 0 || spec.rows.is_empty() {
        return String::new();
    }

    // Determine best & second-best numeric values per column (respecting higher_is_better).
    let mut best_second: Vec<Option<(f64, Option<f64>)>> = Vec::with_capacity(n_cols);
    for (cidx, col) in spec.columns.iter().enumerate() {
        let Some(higher) = col.higher_is_better else {
            best_second.push(None);
            continue;
        };
        let mut vals: Vec<f64> = spec
            .rows
            .iter()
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
    let col_spec = format!("@{{}}l{}@{{}}", "c".repeat(n_cols));
    let mut lines = Vec::new();
    lines.push(format!("\\begin{{{env}}}[t]"));
    lines.push("\\centering".to_string());
    lines.push("\\small".to_string());
    lines.push("\\setlength{\\tabcolsep}{5pt}".to_string());
    lines.push(format!("\\caption{{{}}}", spec.caption.trim()));
    lines.push(format!("\\label{{{}}}", spec.label.trim()));
    let needs_resize = n_cols >= 5 || spec.wide;
    if needs_resize {
        lines.push("\\resizebox{\\linewidth}{!}{%".to_string());
    }
    lines.push(format!("\\begin{{tabular}}{{{col_spec}}}"));
    lines.push("\\toprule".to_string());

    // Optional hierarchical column group header + \cmidrule(lr)
    if !spec.column_groups.is_empty() {
        let mut grp_cells = vec![String::new()];
        let mut cmids = Vec::new();
        let mut cursor = 2usize;
        for g in &spec.column_groups {
            let end = cursor + g.span.saturating_sub(1);
            grp_cells.push(format!(
                "\\multicolumn{{{}}}{{c}}{{\\textbf{{{}}}}}",
                g.span,
                tex_escape(&g.title)
            ));
            cmids.push(format!("\\cmidrule(lr){{{cursor}-{end}}}"));
            cursor = end + 1;
        }
        lines.push(format!("{} \\\\", grp_cells.join(" & ")));
        lines.push(cmids.join(" "));
    }

    // Column headers with direction arrows
    let mut hdr_cells = vec!["\\textbf{Method}".to_string()];
    for col in &spec.columns {
        let arrow = match col.higher_is_better {
            Some(true) => " $\\uparrow$",
            Some(false) => " $\\downarrow$",
            None => "",
        };
        hdr_cells.push(format!("\\textbf{{{}}}{arrow}", tex_escape(&col.name)));
    }
    lines.push(format!("{} \\\\", hdr_cells.join(" & ")));
    lines.push("\\midrule".to_string());

    for row in &spec.rows {
        if row.rule_before {
            lines.push("\\midrule".to_string());
        }
        let mut row_prefix = String::new();
        if row.is_ours {
            row_prefix.push_str("\\rowcolor{tofuTintBlue} ");
        }
        let method_text = if row.is_ours {
            format!("\\textbf{{{}}}", tex_escape(&row.method))
        } else {
            tex_escape(&row.method)
        };
        let method_cell = match row.citation.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(cite) => format!("{method_text} \\citep{{{cite}}}"),
            None => method_text,
        };
        let mut cells_out = vec![format!("{row_prefix}{method_cell}")];
        for (cidx, col) in spec.columns.iter().enumerate() {
            let dec = col.decimals.unwrap_or(2);
            let formatted = match row.cells.get(cidx) {
                Some(TableCell::Text(s)) => tex_escape(s),
                Some(TableCell::Number(v)) => {
                    format_ranked_cell(*v, None, None, dec, best_second[cidx], col.higher_is_better)
                }
                Some(TableCell::Metric { value, std, delta }) => format_ranked_cell(
                    *value,
                    *std,
                    *delta,
                    dec,
                    best_second[cidx],
                    col.higher_is_better,
                ),
                None => "--".to_string(),
            };
            cells_out.push(formatted);
        }
        lines.push(format!("{} \\\\", cells_out.join(" & ")));
    }

    lines.push("\\bottomrule".to_string());
    lines.push("\\end{tabular}".to_string());
    if needs_resize {
        lines.push("}".to_string());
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

    // Check if first line is a header (contains non-numeric values in numeric positions).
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

    // Try 3/4-column `series,x,y[,err]` multi-series line plot first.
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
            series,
            width_cm: None,
            height_cm: None,
            palette: None,
        }));
    }

    // Fallback: categorical bar chart (`method,score[,err]` or single-point `series,x,y`).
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
            width_cm: None,
            height_cm: None,
            palette: None,
        }));
    }
    None
}

/// Dispatch a typed JSON figure spec (`{"kind": "line"|"bar"|"pareto"|"multipanel"|"heatmap"|"paradigm_contrast"|"staged_pipeline", ...}`)
/// to its deterministic pure-vector TikZ/pgfplots renderer.
pub fn render_figure_spec_json(spec: &Value) -> Result<String, String> {
    let kind = spec["kind"]
        .as_str()
        .ok_or_else(|| "figure spec missing 'kind'".to_string())?;
    match kind {
        "line" => {
            let parsed: LineChartSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid line spec: {e}"))?;
            Ok(render_line_chart_tex(&parsed))
        }
        "bar" => {
            let parsed: BarChartSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid bar spec: {e}"))?;
            Ok(render_bar_chart_tex(&parsed))
        }
        "pareto" => {
            let parsed: ParetoPlotSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid pareto spec: {e}"))?;
            Ok(render_pareto_plot_tex(&parsed))
        }
        "multipanel" => {
            let parsed: MultiPanelSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid multipanel spec: {e}"))?;
            Ok(render_multipanel_line_tex(&parsed))
        }
        "heatmap" => {
            let parsed: HeatmapSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid heatmap spec: {e}"))?;
            Ok(render_heatmap_tex(&parsed))
        }
        "paradigm_contrast" => {
            let parsed: ParadigmContrastSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid paradigm_contrast spec: {e}"))?;
            Ok(render_paradigm_contrast_tex(&parsed))
        }
        "staged_pipeline" => {
            let parsed: StagedPipelineSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("invalid staged_pipeline spec: {e}"))?;
            Ok(render_staged_pipeline_tex(&parsed))
        }
        other => Err(format!("unsupported figure kind: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn booktabs_table_ranks_best_bold_and_second_underlined() {
        let spec = TableSpec {
            caption: "Main comparison on benchmarks.".into(),
            label: "tab:main".into(),
            wide: false,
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
                    method: "Baseline A".into(),
                    citation: Some("smith2025".into()),
                    is_ours: false,
                    rule_before: false,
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
                    rule_before: true,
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
        assert!(tex.contains("\\toprule"));
        assert!(tex.contains("\\cmidrule(lr){2-3}"));
        assert!(tex.contains("\\rowcolor{tofuTintBlue}"));
        assert!(tex.contains("\\textbf{81.6}"), "{tex}");
        assert!(tex.contains("\\underline{74.2}"), "{tex}");
        assert!(tex.contains("\\textbf{11.2}"), "{tex}");
        assert!(tex.contains("$\\uparrow$") && tex.contains("$\\downarrow$"));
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

        assert_eq!(
            render_figure_spec_json(&json!({})).unwrap_err(),
            "figure spec missing 'kind'"
        );
        assert_eq!(
            render_figure_spec_json(&json!({"kind": "pie"})).unwrap_err(),
            "unsupported figure kind: pie"
        );
    }
}
