//! Headless High-Performance Flat-Vector Scientific Icon & Diagram Composition Platform.
//!
//! Icon catalog (304+ flat duotone glyphs) and `{{MATH:...}}` / `{{ICON:...}}`
//! macro expansion are consolidated onto Tofu's single visual substrate (`tofu-visual`).
//! This module retains the declarative multi-panel `DiagramSpec` scene-graph compiler.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub use tofu_visual::expand_all_visual_macros as expand_all_figure_macros;
pub use tofu_visual::icons::{
    all_icons, expand_icon_macros, find_icon, render_icon_svg, search_icons, total_icon_count,
    DiagramTone, FlatIcon, FLAT_ICONS,
};

// ── Declarative Multi-Panel Headless Diagram Composer ────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagramSpec {
    #[serde(default = "default_width_mm")]
    pub width_mm: f64,
    #[serde(default = "default_height_mm")]
    pub height_mm: f64,
    pub panels: Vec<DiagramPanel>,
}

fn default_width_mm() -> f64 {
    165.0
}
fn default_height_mm() -> f64 {
    78.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagramPanel {
    pub tag: String,
    pub title: String,
    #[serde(default)]
    pub tone: DiagramTone,
    #[serde(default)]
    pub icon: Option<String>,
    /// Relative column width weight (default 1.0).
    #[serde(default = "default_weight")]
    pub width_weight: f64,
    #[serde(default)]
    pub blocks: Vec<DiagramBlock>,
    #[serde(default)]
    pub footer: Option<String>,
}

fn default_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagramBlock {
    IconCard {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        bullets: Vec<String>,
    },
    EquationCard {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        equation: String,
        #[serde(default)]
        note: Option<String>,
    },
    FlowChain {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        nodes: Vec<FlowNode>,
        #[serde(default)]
        edge_labels: Vec<String>,
    },
    BranchRouter {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        decision: String,
        #[serde(default)]
        decision_icon: Option<String>,
        branches: Vec<RouterBranch>,
    },
    BitRegister {
        title: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        tone: DiagramTone,
        segments: Vec<RegisterSegment>,
        #[serde(default)]
        callout: Option<String>,
    },
    MiniBars {
        #[serde(default)]
        legend: Vec<BarLegendItem>,
        groups: Vec<BarGroup>,
    },
    MetricPills {
        pills: Vec<MetricPill>,
    },
    ConnectorArrow {
        #[serde(default)]
        tone: DiagramTone,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowNode {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterBranch {
    pub edge_label: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterSegment {
    pub label: String,
    #[serde(default)]
    pub sublabel: Option<String>,
    #[serde(default = "default_weight")]
    pub width_weight: f64,
    #[serde(default)]
    pub tone: DiagramTone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarLegendItem {
    pub label: String,
    pub color: String,
    #[serde(default)]
    pub bold: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarGroup {
    pub title: String,
    #[serde(default)]
    pub delta: Option<String>,
    pub bars: Vec<BarItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BarItem {
    /// Value normalized in `[0.0, 1.0]` for bar length.
    pub fraction: f64,
    pub value_label: String,
    pub color: String,
    #[serde(default)]
    pub bold: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricPill {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub tone: DiagramTone,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn safe_color(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('#')
        && (t.len() == 4 || t.len() == 7)
        && t[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        t.to_string()
    } else {
        "#0F766E".to_string()
    }
}

fn icon_or_empty(name: Option<&str>, tone: DiagramTone, size_px: f64) -> String {
    name.and_then(|n| render_icon_svg(n, tone, size_px))
        .unwrap_or_default()
}

fn render_block(block: &DiagramBlock) -> String {
    match block {
        DiagramBlock::ConnectorArrow { tone } => {
            let (stroke, _, _, _, _, _) = tone.palette();
            format!(
                r#"<div class="fs-arrow"><svg viewBox="0 0 20 10" width="12" height="7"><path d="M10,0 L10,7 M6,4 L10,9 L14,4" fill="none" stroke="{stroke}" stroke-width="1.5"/></svg></div>"#
            )
        }
        DiagramBlock::IconCard {
            title,
            icon,
            badge,
            tone,
            body,
            bullets,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let body_html = body
                .as_deref()
                .map(|b| format!(r#"<div class="fs-desc">{}</div>"#, esc(b)))
                .unwrap_or_default();
            let bullets_html = if bullets.is_empty() {
                String::new()
            } else {
                let items: String = bullets
                    .iter()
                    .map(|item| format!(r#"<div class="fs-desc">• {}</div>"#, esc(item)))
                    .collect();
                format!(r#"<div style="margin-top:0.6mm;">{items}</div>"#)
            };
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div>{body_html}{bullets_html}</div>"#,
                esc(title)
            )
        }
        DiagramBlock::EquationCard {
            title,
            icon,
            badge,
            tone,
            equation,
            note,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let note_html = note
                .as_deref()
                .map(|n| {
                    format!(
                        r#"<div class="fs-desc" style="margin-top:0.7mm;">{}</div>"#,
                        esc(n)
                    )
                })
                .unwrap_or_default();
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div><div class="fs-eq" style="border-color:{border};">{}</div>{note_html}</div>"#,
                esc(title),
                esc(equation)
            )
        }
        DiagramBlock::FlowChain {
            title,
            badge,
            tone,
            nodes,
            edge_labels,
        } => {
            let (stroke, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let hdr = if let Some(t) = title.as_deref() {
                let b_html = badge
                    .as_deref()
                    .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                    .unwrap_or_default();
                format!(
                    r#"<div class="fs-hdr" style="color:{hdr_fg};"><span>{}</span>{b_html}</div>"#,
                    esc(t)
                )
            } else {
                String::new()
            };
            let mut row = String::new();
            for (idx, n) in nodes.iter().enumerate() {
                if idx > 0 {
                    let lbl = edge_labels.get(idx - 1).map(|s| esc(s)).unwrap_or_default();
                    row.push_str(&format!(
                        r#"<div class="fs-flow-edge"><span class="fs-edge-lbl">{lbl}</span><svg viewBox="0 0 18 10" width="14" height="8"><path d="M1,5 H14 M11,2 L16,5 L11,8" fill="none" stroke="{stroke}" stroke-width="1.4"/></svg></div>"#
                    ));
                }
                let (_, _, nbg, nbd, nfg, _) = n.tone.palette();
                let nico = icon_or_empty(n.icon.as_deref(), n.tone, 12.0);
                let sub = n
                    .subtitle
                    .as_deref()
                    .map(|s| format!(r#"<div class="fs-node-sub">{}</div>"#, esc(s)))
                    .unwrap_or_default();
                row.push_str(&format!(
                    r#"<div class="fs-node" style="background:{nbg};border-color:{nbd};"><div class="fs-node-top" style="color:{nfg};">{nico}<span>{}</span></div>{sub}</div>"#,
                    esc(&n.title)
                ));
            }
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};">{hdr}<div class="fs-flow">{row}</div></div>"#
            )
        }
        DiagramBlock::BranchRouter {
            title,
            badge,
            tone,
            decision,
            decision_icon,
            branches,
        } => {
            let (stroke, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let hdr = if let Some(t) = title.as_deref() {
                let b_html = badge
                    .as_deref()
                    .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                    .unwrap_or_default();
                format!(
                    r#"<div class="fs-hdr" style="color:{hdr_fg};"><span>{}</span>{b_html}</div>"#,
                    esc(t)
                )
            } else {
                String::new()
            };
            let dico = icon_or_empty(decision_icon.as_deref(), *tone, 12.0);
            let mut b_rows = String::new();
            for br in branches {
                let (bst, _, bbg, bbd, bfg, _) = br.tone.palette();
                let bico = icon_or_empty(br.icon.as_deref(), br.tone, 12.0);
                let sub = br
                    .subtitle
                    .as_deref()
                    .map(|s| format!(r#"<div class="fs-node-sub">{}</div>"#, esc(s)))
                    .unwrap_or_default();
                b_rows.push_str(&format!(
                    r#"<div class="fs-br-row"><span class="fs-br-lbl" style="color:{bst};">{} →</span><div class="fs-br-box" style="background:{bbg};border-color:{bbd};"><div class="fs-node-top" style="color:{bfg};">{bico}<span>{}</span></div>{sub}</div></div>"#,
                    esc(&br.edge_label),
                    esc(&br.title)
                ));
            }
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};">{hdr}<div class="fs-router"><div class="fs-decision" style="border-color:{stroke};color:{hdr_fg};">{dico}<span>{}</span></div><div class="fs-branches">{b_rows}</div></div></div>"#,
                esc(decision)
            )
        }
        DiagramBlock::BitRegister {
            title,
            icon,
            badge,
            tone,
            segments,
            callout,
        } => {
            let (_, _, bg, border, hdr_fg, badge_bg) = tone.palette();
            let badge_fg = tone.badge_text();
            let ico = icon_or_empty(icon.as_deref(), *tone, 13.0);
            let badge_html = badge
                .as_deref()
                .map(|b| format!(r#"<span class="fs-badge" style="background:{badge_bg};color:{badge_fg};">{}</span>"#, esc(b)))
                .unwrap_or_default();
            let segs: String = segments
                .iter()
                .map(|seg| {
                    let (_, _, sbg, sbd, sfg, _) = seg.tone.palette();
                    let w = seg.width_weight.max(0.2);
                    let sub = seg
                        .sublabel
                        .as_deref()
                        .map(|s| format!(r#"<div class="fs-seg-sub">{}</div>"#, esc(s)))
                        .unwrap_or_default();
                    format!(
                        r#"<div class="fs-seg" style="flex:{w};background:{sbg};border-color:{sbd};color:{sfg};"><div class="fs-seg-lbl">{}</div>{sub}</div>"#,
                        esc(&seg.label)
                    )
                })
                .collect();
            let call = callout
                .as_deref()
                .map(|c| format!(r#"<div class="fs-eq" style="margin-top:1.1mm;border-color:{border};color:{hdr_fg};font-weight:700;">{}</div>"#, esc(c)))
                .unwrap_or_default();
            format!(
                r#"<div class="fs-card" style="background:{bg};border-color:{border};"><div class="fs-hdr" style="color:{hdr_fg};"><span class="fs-hdr-l">{ico}<span>{}</span></span>{badge_html}</div><div class="fs-reg">{segs}</div>{call}</div>"#,
                esc(title)
            )
        }
        DiagramBlock::MiniBars { legend, groups } => {
            let leg_html = if legend.is_empty() {
                String::new()
            } else {
                let items: String = legend
                    .iter()
                    .map(|l| {
                        let c = safe_color(&l.color);
                        let fw = if l.bold { "700" } else { "500" };
                        format!(
                            r#"<span><span class="fs-sw" style="background:{c};"></span><span style="font-weight:{fw};">{}</span></span>"#,
                            esc(&l.label)
                        )
                    })
                    .collect();
                format!(r#"<div class="fs-legend">{items}</div>"#)
            };
            let mut g_html = String::new();
            for g in groups {
                let delta = g
                    .delta
                    .as_deref()
                    .map(|d| format!(r#"<span class="fs-delta">{}</span>"#, esc(d)))
                    .unwrap_or_default();
                let mut b_html = String::new();
                for b in &g.bars {
                    let pct = (b.fraction.clamp(0.03, 0.72) * 100.0).round();
                    let c = safe_color(&b.color);
                    let fw = if b.bold { "700" } else { "500" };
                    let vfg = if b.bold { c.as_str() } else { "#475569" };
                    b_html.push_str(&format!(
                        r#"<div class="fs-bar-row"><div class="fs-bar" style="width:{pct}%;background:{c};"></div><span class="fs-bar-val" style="color:{vfg};font-weight:{fw};">{}</span></div>"#,
                        esc(&b.value_label)
                    ));
                }
                g_html.push_str(&format!(
                    r#"<div class="fs-bar-grp"><div class="fs-bar-hdr"><span>{}</span>{delta}</div>{b_html}</div>"#,
                    esc(&g.title)
                ));
            }
            format!(r#"<div class="fs-bars-wrap">{leg_html}{g_html}</div>"#)
        }
        DiagramBlock::MetricPills { pills } => {
            let items: String = pills
                .iter()
                .map(|p| {
                    let (_, _, bg, border, fg, _) = p.tone.palette();
                    let ico = icon_or_empty(p.icon.as_deref(), p.tone, 11.0);
                    format!(
                        r#"<div class="fs-pill" style="background:{bg};border-color:{border};color:{fg};"><div class="fs-pill-v">{ico}<span>{}</span></div><div class="fs-pill-l">{}</div></div>"#,
                        esc(&p.value),
                        esc(&p.label)
                    )
                })
                .collect();
            format!(r#"<div class="fs-pills">{items}</div>"#)
        }
    }
}

/// Compile a declarative `DiagramSpec` into a self-contained HTML+CSS+SVG document
/// ready for deterministic Chromium vector PDF export.
pub fn compile_diagram_html(spec: &DiagramSpec) -> Result<String, String> {
    if spec.panels.is_empty() || spec.panels.len() > 4 {
        return Err(format!(
            "DiagramSpec requires 1..=4 panels, got {}",
            spec.panels.len()
        ));
    }
    let w = spec.width_mm.clamp(70.0, 260.0);
    let h = spec.height_mm.clamp(35.0, 180.0);
    let total_weight: f64 = spec.panels.iter().map(|p| p.width_weight.max(0.2)).sum();
    let cols: String = spec
        .panels
        .iter()
        .map(|p| format!("{:.3}fr", p.width_weight.max(0.2) / total_weight))
        .collect::<Vec<_>>()
        .join(" ");

    let mut panels_html = String::new();
    for panel in &spec.panels {
        let (_, _, _, _, hdr_fg, _) = panel.tone.palette();
        let pico = icon_or_empty(panel.icon.as_deref(), panel.tone, 12.5);
        let blocks: String = panel.blocks.iter().map(render_block).collect();
        let footer = panel
            .footer
            .as_deref()
            .map(|f| format!(r#"<div class="fs-foot">{}</div>"#, esc(f)))
            .unwrap_or_default();
        panels_html.push_str(&format!(
            r#"<div class="fs-panel"><div class="fs-phead"><span class="fs-ptag">{}</span>{pico}<span class="fs-ptitle" style="color:{hdr_fg};">{}</span></div><div class="fs-stack">{blocks}</div>{footer}</div>"#,
            esc(&panel.tag),
            esc(&panel.title)
        ));
    }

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
    font-family: "Inter", "Liberation Sans", "DejaVu Sans", sans-serif;
    color: #0F172A; overflow: hidden;
    -webkit-print-color-adjust: exact; print-color-adjust: exact;
  }}
  .fs-canvas {{
    width: {w:.1}mm; height: {h:.1}mm;
    padding: 2.0mm 2.2mm;
    display: grid; grid-template-columns: {cols};
  }}
  .fs-panel {{ display: flex; flex-direction: column; padding: 0 2.1mm; height: 100%; min-width: 0; }}
  .fs-panel:first-child {{ padding-left: 0; }}
  .fs-panel:last-child {{ padding-right: 0; }}
  .fs-panel + .fs-panel {{ border-left: 0.75pt solid #E2E8F0; }}
  .fs-phead {{
    display: flex; align-items: center; gap: 1.1mm;
    margin-bottom: 1.4mm; padding-bottom: 0.9mm;
    border-bottom: 0.7pt solid #E2E8F0; white-space: nowrap;
  }}
  .fs-ptag {{ font-size: 8.1pt; font-weight: 700; color: #0F172A; }}
  .fs-ptitle {{ font-size: 7.4pt; font-weight: 700; letter-spacing: -0.015em; overflow: hidden; text-overflow: ellipsis; }}
  .fs-stack {{ display: flex; flex-direction: column; justify-content: space-between; flex: 1; gap: 1.2mm; min-height: 0; }}
  .fs-card {{ border-radius: 0.65mm; padding: 1.25mm 1.55mm; background: #FFFFFF; border: 0.6pt solid #D4DAE3; border-left-width: 1.8pt; overflow: hidden; }}
  .fs-hdr {{ display: flex; justify-content: space-between; align-items: center; gap: 1mm; font-size: 6.8pt; font-weight: 700; margin-bottom: 0.6mm; white-space: nowrap; }}
  .fs-hdr-l {{ display: inline-flex; align-items: center; gap: 1.0mm; min-width: 0; }}
  .fs-badge {{ font-size: 6.0pt; font-weight: 600; padding: 0.2mm 0.95mm; border-radius: 0.45mm; border: 0.5pt solid #CBD5E1; white-space: nowrap; flex-shrink: 0; }}
  .fs-desc {{ font-size: 6.3pt; color: #334155; line-height: 1.26; }}
  .fs-eq {{
    background: #F7F8FA; border: 0.55pt solid #D4DAE3; border-radius: 0.5mm;
    padding: 0.8mm 1.0mm; margin-top: 0.5mm; font-size: 6.8pt; text-align: center;
    font-family: "Latin Modern Roman", "DejaVu Serif", serif; color: #181C24;
  }}
  .fs-arrow {{ display: flex; justify-content: center; align-items: center; height: 2.0mm; margin: -0.5mm 0; }}
  .fs-flow {{ display: flex; align-items: stretch; justify-content: space-between; gap: 0.8mm; }}
  .fs-node {{ flex: 1; border-radius: 0.55mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; padding: 0.9mm 1.0mm; text-align: center; min-width: 0; }}
  .fs-node-top {{ display: inline-flex; align-items: center; justify-content: center; gap: 0.7mm; font-size: 6.5pt; font-weight: 700; }}
  .fs-node-sub {{ font-size: 6.1pt; color: #475569; margin-top: 0.3mm; }}
  .fs-flow-edge {{ display: flex; flex-direction: column; align-items: center; justify-content: center; flex-shrink: 0; }}
  .fs-edge-lbl {{ font-size: 6.0pt; color: #64748B; font-weight: 600; }}
  .fs-router {{ display: flex; align-items: center; gap: 1.4mm; }}
  .fs-decision {{ display: inline-flex; align-items: center; gap: 0.7mm; padding: 1.0mm 1.5mm; border-radius: 0.65mm; background: #FFFFFF; border: 0.8pt solid #1D4E6E; font-size: 6.4pt; font-weight: 700; white-space: nowrap; flex-shrink: 0; }}
  .fs-branches {{ flex: 1; display: flex; flex-direction: column; gap: 0.9mm; min-width: 0; }}
  .fs-br-row {{ display: flex; align-items: center; gap: 1.0mm; }}
  .fs-br-lbl {{ font-size: 6.1pt; font-weight: 700; white-space: nowrap; }}
  .fs-br-box {{ flex: 1; border-radius: 0.55mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; padding: 0.7mm 1.0mm; }}
  .fs-reg {{ display: flex; gap: 0.6mm; margin-top: 0.6mm; }}
  .fs-seg {{ border-radius: 0.45mm; background: #FFFFFF; border: 0.65pt solid #CBD5E1; border-top-width: 1.6pt; padding: 0.85mm 0.55mm; text-align: center; }}
  .fs-seg-lbl {{ font-size: 6.3pt; font-weight: 700; }}
  .fs-seg-sub {{ font-size: 6.0pt; opacity: 0.85; margin-top: 0.2mm; }}
  .fs-bars-wrap {{ display: flex; flex-direction: column; gap: 1.4mm; flex: 1; }}
  .fs-legend {{ display: flex; flex-wrap: wrap; justify-content: center; gap: 2.0mm; font-size: 6.0pt; color: #334155; white-space: nowrap; }}
  .fs-sw {{ display: inline-block; width: 2.2mm; height: 1.8mm; border-radius: 0.4mm; vertical-align: middle; margin-right: 0.5mm; }}
  .fs-bar-grp {{ display: flex; flex-direction: column; gap: 0.6mm; padding-bottom: 1.0mm; border-bottom: 0.5pt solid #F1F5F9; }}
  .fs-bar-hdr {{ display: flex; justify-content: space-between; font-size: 6.7pt; font-weight: 700; color: #1E293B; }}
  .fs-delta {{ font-size: 6.2pt; color: #0F766E; font-weight: 700; }}
  .fs-bar-row {{ display: flex; align-items: center; gap: 1.2mm; }}
  .fs-bar {{ height: 2.5mm; border-radius: 0.6mm; }}
  .fs-bar-val {{ font-size: 6.3pt; white-space: nowrap; }}
  .fs-pills {{ display: flex; gap: 1.1mm; }}
  .fs-pill {{ flex: 1; border-radius: 1.2mm; border: 0.6pt solid #CBD5E1; padding: 0.9mm 0.7mm; text-align: center; }}
  .fs-pill-v {{ display: inline-flex; align-items: center; justify-content: center; gap: 0.6mm; font-size: 7.2pt; font-weight: 700; }}
  .fs-pill-l {{ font-size: 6.1pt; margin-top: 0.2mm; opacity: 0.9; }}
  .fs-foot {{ margin-top: 1.0mm; padding-top: 0.9mm; border-top: 0.5pt solid #E2E8F0; font-size: 6.1pt; color: #475569; text-align: center; }}
</style>
</head>
<body>
<div class="fs-canvas">{panels_html}</div>
</body>
</html>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_icon_catalog_has_unique_ids_and_valid_svg() {
        assert!(FLAT_ICONS.len() >= 40);
        let mut ids = std::collections::HashSet::new();
        for icon in FLAT_ICONS {
            assert!(ids.insert(icon.id), "duplicate icon id: {}", icon.id);
            let svg = render_icon_svg(icon.id, DiagramTone::Teal, 16.0).expect("render");
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
            assert!(!svg.contains("{{STROKE}}") && !svg.contains("{{FILL}}"));
        }
        assert_eq!(find_icon("frozen").map(|i| i.id), Some("lock"));
        assert_eq!(find_icon("robot").map(|i| i.id), Some("agent"));
        assert!(!search_icons(Some("gate")).is_empty());
    }

    #[test]
    fn expand_icon_macros_replaces_known_and_preserves_unknown() {
        let src =
            "<div>{{ICON:lock:cobalt:16}} {{ICON:shield_check:teal}} {{ICON:nonexistent}}</div>";
        let out = expand_icon_macros(src);
        assert!(out.contains(r##"stroke="#1D4E6E""##));
        assert!(out.contains(r##"stroke="#1B655E""##));
        assert!(out.contains("{{ICON:nonexistent}}"));
    }

    #[test]
    fn compile_diagram_html_produces_pure_vector_html_with_all_primitives() {
        let spec = DiagramSpec {
            width_mm: 165.0,
            height_mm: 78.0,
            panels: vec![
                DiagramPanel {
                    tag: "(a)".into(),
                    title: "BF16 Register Trap".into(),
                    tone: DiagramTone::Crimson,
                    icon: Some("bits".into()),
                    width_weight: 1.0,
                    blocks: vec![
                        DiagramBlock::BitRegister {
                            title: "IEEE-754 BF16".into(),
                            icon: Some("cpu".into()),
                            badge: Some("16-bit".into()),
                            tone: DiagramTone::Crimson,
                            segments: vec![
                                RegisterSegment {
                                    label: "S".into(),
                                    sublabel: Some("1b".into()),
                                    width_weight: 1.0,
                                    tone: DiagramTone::Crimson,
                                },
                                RegisterSegment {
                                    label: "Exponent".into(),
                                    sublabel: Some("8b".into()),
                                    width_weight: 4.0,
                                    tone: DiagramTone::Cobalt,
                                },
                                RegisterSegment {
                                    label: "Mantissa".into(),
                                    sublabel: Some("7b".into()),
                                    width_weight: 3.5,
                                    tone: DiagramTone::Amber,
                                },
                            ],
                            callout: Some("|u| < 0.5 ULP ⇒ swallowed".into()),
                        },
                        DiagramBlock::MetricPills {
                            pills: vec![
                                MetricPill {
                                    value: "0.000".into(),
                                    label: "BF16 EM".into(),
                                    icon: Some("fail".into()),
                                    tone: DiagramTone::Crimson,
                                },
                                MetricPill {
                                    value: "0.819".into(),
                                    label: "ULP-Scope".into(),
                                    icon: Some("pass".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                        },
                    ],
                    footer: None,
                },
                DiagramPanel {
                    tag: "(b)".into(),
                    title: "Gated Control".into(),
                    tone: DiagramTone::Teal,
                    icon: Some("shield_check".into()),
                    width_weight: 1.35,
                    blocks: vec![
                        DiagramBlock::FlowChain {
                            title: Some("Pipeline".into()),
                            badge: Some("O(1)".into()),
                            tone: DiagramTone::Cobalt,
                            nodes: vec![
                                FlowNode {
                                    title: "Sense".into(),
                                    subtitle: Some("ρ".into()),
                                    icon: Some("search".into()),
                                    tone: DiagramTone::Cobalt,
                                },
                                FlowNode {
                                    title: "Gate".into(),
                                    subtitle: Some("2D MLP".into()),
                                    icon: Some("shield_check".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                            edge_labels: vec!["live".into()],
                        },
                        DiagramBlock::ConnectorArrow {
                            tone: DiagramTone::Teal,
                        },
                        DiagramBlock::BranchRouter {
                            title: Some("Scope Router".into()),
                            badge: Some("0 B/p".into()),
                            tone: DiagramTone::Teal,
                            decision: "1D Norm?".into(),
                            decision_icon: Some("router".into()),
                            branches: vec![
                                RouterBranch {
                                    edge_label: "Yes".into(),
                                    title: "Skip 100%".into(),
                                    subtitle: None,
                                    icon: Some("lock".into()),
                                    tone: DiagramTone::Neutral,
                                },
                                RouterBranch {
                                    edge_label: "No".into(),
                                    title: "Active SR".into(),
                                    subtitle: None,
                                    icon: Some("lightning".into()),
                                    tone: DiagramTone::Teal,
                                },
                            ],
                        },
                    ],
                    footer: None,
                },
                DiagramPanel {
                    tag: "(c)".into(),
                    title: "Payoff".into(),
                    tone: DiagramTone::Neutral,
                    icon: Some("bar_chart".into()),
                    width_weight: 0.9,
                    blocks: vec![DiagramBlock::MiniBars {
                        legend: vec![
                            BarLegendItem {
                                label: "Base".into(),
                                color: "#CBD5E1".into(),
                                bold: false,
                            },
                            BarLegendItem {
                                label: "Ours".into(),
                                color: "#0F766E".into(),
                                bold: true,
                            },
                        ],
                        groups: vec![BarGroup {
                            title: "Held-Out EM".into(),
                            delta: Some("+81 pts".into()),
                            bars: vec![
                                BarItem {
                                    fraction: 0.05,
                                    value_label: "0.006".into(),
                                    color: "#DC2626".into(),
                                    bold: false,
                                },
                                BarItem {
                                    fraction: 0.65,
                                    value_label: "0.819".into(),
                                    color: "#0F766E".into(),
                                    bold: true,
                                },
                            ],
                        }],
                    }],
                    footer: Some("3 model families".into()),
                },
            ],
        };
        let html = compile_diagram_html(&spec).expect("compile");
        assert!(html.contains("@page { size: 165.0mm 78.0mm; margin: 0; }"));
        assert!(html.contains("<svg class=\"fs-ico\""));
        assert!(html.contains("IEEE-754 BF16"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn expanded_icon_catalog_has_300_plus_unique_valid_duotone_icons() {
        use std::collections::HashSet;
        assert!(
            total_icon_count() >= 300,
            "expected >= 300 curated icons, got {}",
            total_icon_count()
        );
        let mut seen = HashSet::new();
        for icon in all_icons() {
            assert!(
                seen.insert(icon.id),
                "duplicate icon id '{}' in catalog",
                icon.id
            );
            assert!(
                icon.svg_inner.contains("{{STROKE}}"),
                "icon '{}' missing {{{{STROKE}}}} token",
                icon.id
            );
        }
        let expanded = expand_icon_macros("{{ICON:rmsnorm:cobalt:16}} {{ICON:foata_wave:teal:14}}");
        assert_eq!(expanded.matches("<svg class=\"fs-ico\"").count(), 2);
        assert!(!expanded.contains("{{ICON:"));
    }
}
