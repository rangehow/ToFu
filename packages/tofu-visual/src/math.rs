//! Native Rust LaTeX Computer Modern -> Inline Pure-Vector SVG Math Engine.
//!
//! Shared single authority for both academic paper figures and slide decks.
//! Expands `{{MATH:<latex_expr>[|<font_pt>][|<color_hex>]}}` macros inside HTML
//! and SVG documents into 100% pure-vector, zero-external-font inline `<svg>`
//! Computer Modern paths via a single batched `latex` + `dvisvgm --no-fonts
//! --exact-bbox` invocation (with process-local content-addressed caching).

#![forbid(unsafe_code)]

use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MATH_COMPILE_TIMEOUT: Duration = Duration::from_secs(20);
const LATEX_BASE_PT: f64 = 12.0;

#[derive(Debug, Clone)]
struct CachedMathSvg {
    view_box: String,
    width_pt: f64,
    height_pt: f64,
    inner_body: String,
}

fn math_cache() -> &'static Mutex<HashMap<String, CachedMathSvg>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedMathSvg>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn sanitize_color(raw: Option<&str>) -> String {
    let Some(t) = raw.map(str::trim) else {
        return "currentColor".to_string();
    };
    if t.starts_with('#')
        && (t.len() == 4 || t.len() == 7)
        && t[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        t.to_string()
    } else {
        "currentColor".to_string()
    }
}

/// Reject dangerous TeX file/shell primitives inside `{{MATH:...}}` expressions.
pub fn is_safe_math_expr(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed.len() > 600 {
        return false;
    }
    let lc = trimmed.to_ascii_lowercase();
    for forbidden in [
        "\\input",
        "\\include",
        "\\write",
        "\\openin",
        "\\openout",
        "\\read",
        "\\catcode",
        "\\def",
        "\\edef",
        "\\gdef",
        "\\xdef",
        "\\let",
        "\\csname",
        "\\special",
        "\\immediate",
        "\\verbatim",
        "\\usepackage",
    ] {
        if lc.contains(forbidden) {
            return false;
        }
    }
    true
}

fn run_bounded_cmd(cmd: &mut Command, cwd: &Path, timeout: Duration) -> bool {
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn parse_dvisvgm_svg(raw_svg: &str, expr_key: &str) -> Option<CachedMathSvg> {
    static RE_W: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_H: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_VB: OnceLock<Option<Regex>> = OnceLock::new();
    let re_w = RE_W
        .get_or_init(|| Regex::new(r#"width=['"]([0-9.]+)pt['"]"#).ok())
        .as_ref()?;
    let re_h = RE_H
        .get_or_init(|| Regex::new(r#"height=['"]([0-9.]+)pt['"]"#).ok())
        .as_ref()?;
    let re_vb = RE_VB
        .get_or_init(|| Regex::new(r#"viewBox=['"]([^'"]+)['"]"#).ok())
        .as_ref()?;

    let width_pt: f64 = re_w.captures(raw_svg)?[1].parse().ok()?;
    let height_pt: f64 = re_h.captures(raw_svg)?[1].parse().ok()?;
    let view_box = re_vb.captures(raw_svg)?[1].to_string();

    let svg_open_end = raw_svg.find("<svg")?;
    let body_start = raw_svg[svg_open_end..].find('>')? + svg_open_end + 1;
    let body_end = raw_svg.rfind("</svg>")?;
    if body_end <= body_start {
        return None;
    }
    let mut inner = raw_svg[body_start..body_end].trim().to_string();

    // Namespace all dvisvgm glyph/page IDs deterministically so multiple equations
    // embedded inside one HTML/SVG canvas never collide on `#g0-13` / `#page1`.
    let hash_hex = tofu_bytes_util::sha256_hex(expr_key.as_bytes());
    let prefix = format!("tm{}", &hash_hex[..8]);

    static RE_ID: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_HREF: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(re_id) = RE_ID
        .get_or_init(|| Regex::new(r#"id=['"]([^'"]+)['"]"#).ok())
        .as_ref()
    {
        inner = re_id
            .replace_all(&inner, |caps: &regex::Captures<'_>| {
                format!(r#"id="{prefix}-{}""#, &caps[1])
            })
            .into_owned();
    }
    if let Some(re_href) = RE_HREF
        .get_or_init(|| Regex::new(r#"(?:xlink:)?href=['"]#([^'"]+)['"]"#).ok())
        .as_ref()
    {
        inner = re_href
            .replace_all(&inner, |caps: &regex::Captures<'_>| {
                format!(r##"href="#{prefix}-{}""##, &caps[1])
            })
            .into_owned();
    }

    Some(CachedMathSvg {
        view_box,
        width_pt,
        height_pt,
        inner_body: inner,
    })
}

/// Compile a batch of distinct LaTeX math expressions in ONE `latex` + ONE `dvisvgm` call.
fn compile_math_batch(exprs: &[String]) -> HashMap<String, CachedMathSvg> {
    let mut out = HashMap::new();
    if exprs.is_empty() {
        return out;
    }
    let stamp = format!(
        "tofu-figmath-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_dir = std::env::temp_dir().join(stamp);
    if std::fs::create_dir_all(&tmp_dir).is_err() {
        return out;
    }

    let mut tex = String::from(
        "\\documentclass[12pt]{article}\n\
         \\usepackage{amsmath,amssymb,mathtools}\n\
         \\textwidth=720pt\\hsize=720pt\n\
         \\pagestyle{empty}\n\
         \\begin{document}\n",
    );
    for (idx, expr) in exprs.iter().enumerate() {
        if idx > 0 {
            tex.push_str("\\newpage\n");
        }
        tex.push_str("\\noindent$\\displaystyle ");
        tex.push_str(expr.trim());
        tex.push_str("$\n");
    }
    tex.push_str("\\end{document}\n");

    let tex_path = tmp_dir.join("batch.tex");
    if std::fs::write(&tex_path, tex).is_err() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return out;
    }

    let mut latex_cmd = Command::new("latex");
    latex_cmd
        .env("openin_any", "p")
        .env("openout_any", "p")
        .args([
            "-no-shell-escape",
            "-interaction=nonstopmode",
            "-halt-on-error",
            "batch.tex",
        ]);
    if !run_bounded_cmd(&mut latex_cmd, &tmp_dir, MATH_COMPILE_TIMEOUT) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return out;
    }

    let page_arg = format!("--page=1-{}", exprs.len());
    let mut dvi_cmd = Command::new("dvisvgm");
    dvi_cmd.args([
        "--no-fonts",
        "--exact-bbox",
        "--zoom=1",
        &page_arg,
        "-o",
        "eq-%p.svg",
        "batch.dvi",
    ]);
    if !run_bounded_cmd(&mut dvi_cmd, &tmp_dir, MATH_COMPILE_TIMEOUT) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return out;
    }

    let digits = exprs.len().to_string().len();
    for (idx, expr) in exprs.iter().enumerate() {
        let pno = idx + 1;
        let cand1 = tmp_dir.join(format!("eq-{pno}.svg"));
        let cand2 = tmp_dir.join(format!("eq-{pno:0digits$}.svg"));
        let svg_path = if cand1.is_file() { cand1 } else { cand2 };
        if let Ok(raw) = std::fs::read_to_string(&svg_path) {
            if let Some(parsed) = parse_dvisvgm_svg(&raw, expr) {
                out.insert(expr.clone(), parsed);
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
    out
}

fn render_cached_math_svg(
    cached: &CachedMathSvg,
    font_pt: f64,
    color: &str,
    inline_svg_mode: bool,
) -> String {
    let scale = font_pt.clamp(5.0, 48.0) / LATEX_BASE_PT;
    let w_pt = cached.width_pt * scale;
    let h_pt = cached.height_pt * scale;
    let vb = &cached.view_box;
    let body = &cached.inner_body;
    if inline_svg_mode {
        format!(
            r#"<svg class="fs-math" width="{w_pt:.2}pt" height="{h_pt:.2}pt" viewBox="{vb}" xmlns="http://www.w3.org/2000/svg"><g fill="{color}">{body}</g></svg>"#
        )
    } else {
        format!(
            r#"<svg class="fs-math" width="{w_pt:.2}pt" height="{h_pt:.2}pt" viewBox="{vb}" style="display:inline-block;vertical-align:-0.18em;overflow:visible;" xmlns="http://www.w3.org/2000/svg"><g fill="{color}">{body}</g></svg>"#
        )
    }
}

fn fallback_styled_math_html(expr: &str, font_pt: f64, color: &str) -> String {
    let cleaned = expr
        .replace("\\max", "max")
        .replace("\\min", "min")
        .replace("\\log", "log")
        .replace("\\alpha", "α")
        .replace("\\beta", "β")
        .replace("\\gamma", "γ")
        .replace("\\theta", "θ")
        .replace("\\tau", "τ")
        .replace("\\lambda", "λ")
        .replace("\\sigma", "σ")
        .replace("\\le", "≤")
        .replace("\\leq", "≤")
        .replace("\\ge", "≥")
        .replace("\\geq", "≥")
        .replace("\\times", "×")
        .replace("\\to", "→")
        .replace("\\approx", "≈")
        .replace("\\propto", "∝")
        .replace("\\cdot", "·")
        .replace("\\mathrm{", "")
        .replace("\\text{", "")
        .replace(['{', '}'], "");
    let escaped = cleaned
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<span class="fs-math-fb" style="font-family:'Latin Modern Roman','STIX Two Text','DejaVu Serif',serif;font-style:italic;font-size:{font_pt:.2}pt;color:{color};">{escaped}</span>"#
    )
}

#[derive(Debug, Clone)]
struct MathMacroSpan {
    start: usize,
    end: usize,
    expr: String,
    font_pt: f64,
    color: String,
}

fn find_math_macros(source: &str, default_pt: f64) -> Vec<MathMacroSpan> {
    let mut spans = Vec::new();
    let needle = "{{MATH:";
    let mut cursor = 0usize;
    while let Some(rel) = source[cursor..].find(needle) {
        let start = cursor + rel;
        let payload_start = start + needle.len();
        let bytes = source.as_bytes();
        let mut i = payload_start;
        let mut brace_depth = 0usize;
        let mut found_end = None;
        while i + 1 < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'{' {
                brace_depth += 1;
                i += 1;
                continue;
            }
            if bytes[i] == b'}' {
                if brace_depth == 0 && bytes[i + 1] == b'}' {
                    found_end = Some(i);
                    break;
                }
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            i += 1;
        }
        let Some(payload_end) = found_end else {
            break;
        };
        let payload = &source[payload_start..payload_end];
        let parts: Vec<&str> = payload.split('|').collect();
        let expr = parts.first().copied().unwrap_or("").trim().to_string();
        let font_pt = parts
            .get(1)
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(default_pt);
        let color = sanitize_color(parts.get(2).copied());
        spans.push(MathMacroSpan {
            start,
            end: payload_end + 2,
            expr,
            font_pt,
            color,
        });
        cursor = payload_end + 2;
    }
    spans
}

/// Expand all `{{MATH:<latex>[|<font_pt>][|<color_hex>]}}` macros in HTML or SVG
/// using default print size `8.5pt` when size is omitted.
pub fn expand_math_macros(source: &str) -> String {
    expand_math_macros_with_default_pt(source, 8.5)
}

/// Expand `{{MATH:...}}` macros with a caller-provided default font size in points
/// (e.g. `8.5pt` for academic paper figures, `16.0pt` for widescreen slides).
pub fn expand_math_macros_with_default_pt(source: &str, default_pt: f64) -> String {
    let spans = find_math_macros(source, default_pt);
    if spans.is_empty() {
        return source.to_string();
    }

    let mut missing = Vec::new();
    {
        let guard = math_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for sp in &spans {
            if is_safe_math_expr(&sp.expr)
                && !guard.contains_key(&sp.expr)
                && !missing.contains(&sp.expr)
            {
                missing.push(sp.expr.clone());
            }
        }
    }
    if !missing.is_empty() {
        let compiled = compile_math_batch(&missing);
        if !compiled.is_empty() {
            let mut guard = math_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (k, v) in compiled {
                guard.insert(k, v);
            }
        }
    }

    let trimmed_start = source.trim_start();
    let is_raw_svg = trimmed_start.starts_with("<svg") || trimmed_start.starts_with("<?xml");
    let guard = math_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = String::with_capacity(source.len() + spans.len() * 512);
    let mut last = 0usize;
    for sp in &spans {
        out.push_str(&source[last..sp.start]);
        if !is_safe_math_expr(&sp.expr) {
            out.push_str(&fallback_styled_math_html(&sp.expr, sp.font_pt, &sp.color));
        } else if let Some(cached) = guard.get(&sp.expr) {
            out.push_str(&render_cached_math_svg(
                cached, sp.font_pt, &sp.color, is_raw_svg,
            ));
        } else {
            out.push_str(&fallback_styled_math_html(&sp.expr, sp.font_pt, &sp.color));
        }
        last = sp.end;
    }
    out.push_str(&source[last..]);
    out
}

/// Render a standalone LaTeX expression directly to a self-contained SVG string
/// (useful for PPTX image-asset embedding when exporting slide math blocks).
pub fn render_math_to_standalone_svg(expr: &str, font_pt: f64, color: &str) -> Option<String> {
    if !is_safe_math_expr(expr) {
        return None;
    }
    let clean_color = sanitize_color(Some(color));
    let mut guard = math_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.contains_key(expr) {
        drop(guard);
        let compiled = compile_math_batch(&[expr.to_string()]);
        guard = math_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in compiled {
            guard.insert(k, v);
        }
    }
    let cached = guard.get(expr)?;
    Some(render_cached_math_svg(cached, font_pt, &clean_color, true))
}

/// True when `latex` and `dvisvgm` are both available on `PATH`.
pub fn dvisvgm_available() -> bool {
    Command::new("dvisvgm")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && Command::new("latex")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_math_macros_balances_nested_latex_braces() {
        let src = r#"<div>Ceiling {{MATH:D_{\max}(N) = \min(\alpha_0 N, C_0 N^{\gamma})|8.5|#1E293B}} and {{MATH:\tau_{\mathrm{mem}} = \tau_{\mathrm{gen}}}}</div>"#;
        let spans = find_math_macros(src, 8.5);
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0].expr,
            r"D_{\max}(N) = \min(\alpha_0 N, C_0 N^{\gamma})"
        );
        assert!((spans[0].font_pt - 8.5).abs() < 1e-6);
        assert_eq!(spans[0].color, "#1E293B");
        assert_eq!(spans[1].expr, r"\tau_{\mathrm{mem}} = \tau_{\mathrm{gen}}");
    }

    #[test]
    fn expand_math_macros_compiles_real_computer_modern_vector_svg_when_available() {
        let src =
            r#"<div>{{MATH:D_{\max}(N) = \min(\alpha_0 N, C_0 N^{\gamma})|16|#0F172A}}</div>"#;
        let out = expand_math_macros(src);
        assert!(!out.contains("{{MATH:"));
        if dvisvgm_available() {
            assert!(out.contains(r#"<svg class="fs-math""#), "{out}");
            assert!(out.contains("<path "), "{out}");
            assert!(out.contains(r##"fill="#0F172A""##), "{out}");
        } else {
            assert!(out.contains("fs-math-fb"), "{out}");
        }
    }

    #[test]
    fn unsafe_latex_primitives_are_rejected_and_never_compiled() {
        assert!(!is_safe_math_expr(r"\input{/etc/passwd}"));
        assert!(!is_safe_math_expr(r"\write18{id}"));
        assert!(is_safe_math_expr(
            r"\mathcal{L}_{\mathrm{SimPO}}(\pi_\theta)"
        ));
    }
}
