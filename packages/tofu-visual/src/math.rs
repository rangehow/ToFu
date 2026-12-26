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
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MATH_COMPILE_TIMEOUT: Duration = Duration::from_secs(20);
const TOOL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_WAIT_GRACE: Duration = Duration::from_millis(200);
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);
const LATEX_BASE_PT: f64 = 12.0;

static MATH_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn is_valid_math_hex_color(t: &str) -> bool {
    t.starts_with('#')
        && (t.len() == 4 || t.len() == 7)
        && t[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn sanitize_color(raw: Option<&str>) -> String {
    let Some(t) = raw.map(str::trim) else {
        return "currentColor".to_string();
    };
    if is_valid_math_hex_color(t) {
        t.to_string()
    } else {
        "currentColor".to_string()
    }
}

/// Reject dangerous TeX file/shell primitives and `^^` escape sequences inside `{{MATH:...}}`.
pub fn is_safe_math_expr(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() || trimmed.len() > 600 {
        return false;
    }
    // Reject TeX `^^` character-code escapes (e.g. `\^^69nput` bypassing `\input`)
    // and non-whitespace control characters.
    if trimmed.contains("^^")
        || trimmed
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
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
        "\\readline",
        "\\catcode",
        "\\def",
        "\\edef",
        "\\gdef",
        "\\xdef",
        "\\let",
        "\\futurelet",
        "\\csname",
        "\\special",
        "\\immediate",
        "\\verbatim",
        "\\usepackage",
        "\\scantokens",
        "\\directlua",
        "\\luaexec",
        "\\pdfliteral",
        "\\newwrite",
        "\\newread",
        "\\newcommand",
        "\\renewcommand",
        "\\expandafter",
    ] {
        if lc.contains(forbidden) {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn configure_isolated_process_group(_cmd: &mut Command) {}

#[cfg(any(unix, test))]
fn should_signal_process_group(pid: u32, self_pid: u32, caller_pgid: Option<u32>) -> bool {
    pid > 1
        && pid <= i32::MAX as u32
        && pid != self_pid
        && matches!(caller_pgid, Some(pgid) if pgid != pid)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_pgid(stat: &str) -> Option<u32> {
    let after_comm = stat.rfind(')')?.checked_add(1)?;
    stat.get(after_comm..)?
        .split_whitespace()
        .nth(2)?
        .parse::<u32>()
        .ok()
}

#[cfg(target_os = "linux")]
fn current_process_group_id() -> Option<u32> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat_pgid(&stat)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_process_group_id() -> Option<u32> {
    let output = Command::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn unix_kill_program() -> Option<&'static str> {
    if Path::new("/bin/kill").is_file() {
        Some("/bin/kill")
    } else if Path::new("/usr/bin/kill").is_file() {
        Some("/usr/bin/kill")
    } else {
        None
    }
}

#[cfg(unix)]
fn wait_killer_bounded(child: &mut Child) {
    let deadline = Instant::now() + KILL_WAIT_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(remaining.min(KILL_POLL_INTERVAL));
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_group_if_owned(pid: u32) {
    if !should_signal_process_group(pid, std::process::id(), current_process_group_id()) {
        return;
    }
    let Some(program) = unix_kill_program() else {
        return;
    };
    let Ok(mut killer) = Command::new(program)
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    wait_killer_bounded(&mut killer);
}

#[cfg(not(unix))]
fn kill_process_group_if_owned(_pid: u32) {}

struct ProcessGroupGuard {
    child: Child,
    reaped: bool,
}

impl ProcessGroupGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn kill_group_and_reap(&mut self) {
        kill_process_group_if_owned(self.child.id());
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_group_and_reap();
    }
}

fn run_bounded_cmd(cmd: &mut Command, cwd: &Path, timeout: Duration) -> bool {
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_isolated_process_group(cmd);
    let Ok(child) = cmd.spawn() else {
        return false;
    };
    let mut guard = ProcessGroupGuard::new(child);
    let start = Instant::now();
    loop {
        match guard.child.try_wait() {
            Ok(Some(status)) => {
                guard.reaped = true;
                kill_process_group_if_owned(guard.child.id());
                return status.success();
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    guard.kill_group_and_reap();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                guard.kill_group_and_reap();
                return false;
            }
        }
    }
}

struct MathTempDir {
    path: PathBuf,
}

impl MathTempDir {
    fn create() -> Option<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..64 {
            let seq = MATH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("tofu-figmath-{pid}-{stamp}-{seq}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Some(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for MathTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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
fn compile_math_batch_once(exprs: &[String]) -> HashMap<String, CachedMathSvg> {
    let mut out = HashMap::new();
    if exprs.is_empty() {
        return out;
    }
    let Some(tmp_dir) = MathTempDir::create() else {
        return out;
    };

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

    let tex_path = tmp_dir.path.join("batch.tex");
    if std::fs::write(&tex_path, tex).is_err() {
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
    if !run_bounded_cmd(&mut latex_cmd, &tmp_dir.path, MATH_COMPILE_TIMEOUT) {
        return out;
    }

    let page_arg = format!("--page=1-{}", exprs.len());
    let mut dvi_cmd = Command::new("dvisvgm");
    dvi_cmd.args([
        "--no-fonts",
        "--no-specials",
        "--exact-bbox",
        "--zoom=1",
        &page_arg,
        "-o",
        "eq-%p.svg",
        "batch.dvi",
    ]);
    if !run_bounded_cmd(&mut dvi_cmd, &tmp_dir.path, MATH_COMPILE_TIMEOUT) {
        return out;
    }

    let digits = exprs.len().to_string().len();
    for (idx, expr) in exprs.iter().enumerate() {
        let pno = idx + 1;
        let cand1 = tmp_dir.path.join(format!("eq-{pno}.svg"));
        let cand2 = tmp_dir.path.join(format!("eq-{pno:0digits$}.svg"));
        let svg_path = if cand1.is_file() { cand1 } else { cand2 };
        if let Ok(raw) = std::fs::read_to_string(&svg_path) {
            if let Some(parsed) = parse_dvisvgm_svg(&raw, expr) {
                out.insert(expr.clone(), parsed);
            }
        }
    }

    out
}

/// Compile a batch of distinct LaTeX math expressions, falling back to isolated
/// single-expression compilation when one malformed expression poisons the batch.
fn compile_math_batch(exprs: &[String]) -> HashMap<String, CachedMathSvg> {
    let mut out = compile_math_batch_once(exprs);
    if out.is_empty() && exprs.len() > 1 {
        for expr in exprs {
            for (k, v) in compile_math_batch_once(std::slice::from_ref(expr)) {
                out.insert(k, v);
            }
        }
    }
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

fn fallback_styled_math(expr: &str, font_pt: f64, color: &str, is_raw_svg: bool) -> String {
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
    let escaped = tofu_bytes_util::html_escape(&cleaned);
    let pt = if font_pt.is_finite() {
        font_pt.clamp(5.0, 48.0)
    } else {
        8.5
    };
    let clean_color = sanitize_color(Some(color));
    if is_raw_svg {
        format!(
            r#"<text class="fs-math-fb" font-family="Latin Modern Roman, STIX Two Text, DejaVu Serif, serif" font-style="italic" font-size="{pt:.2}pt" fill="{clean_color}">{escaped}</text>"#
        )
    } else {
        format!(
            r#"<span class="fs-math-fb" style="font-family:'Latin Modern Roman','STIX Two Text','DejaVu Serif',serif;font-style:italic;font-size:{pt:.2}pt;color:{clean_color};">{escaped}</span>"#
        )
    }
}

#[derive(Debug, Clone)]
struct MathMacroSpan {
    start: usize,
    end: usize,
    expr: String,
    font_pt: f64,
    color: String,
}

fn rfind_unescaped_pipe(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == b'|' {
            let mut backslashes = 0usize;
            let mut j = i;
            while j > 0 && bytes[j - 1] == b'\\' {
                backslashes += 1;
                j -= 1;
            }
            if backslashes % 2 == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn parse_font_pt_token(raw: &str) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let val = t.parse::<f64>().ok()?;
    (val.is_finite() && val > 0.0).then_some(val)
}

/// Parse trailing optional `|<pt>` and `|#hex` options from the right so LaTeX
/// expressions containing `|x|`, `P(y|x)`, or `\|v\|` are never truncated.
fn parse_math_macro_payload(payload: &str, default_pt: f64) -> (String, f64, String) {
    let mut rest = payload.trim();
    let mut color = "currentColor".to_string();
    let mut font_pt = default_pt;

    if let Some(pipe_idx) = rfind_unescaped_pipe(rest) {
        let prefix = &rest[..pipe_idx];
        let tail = rest[pipe_idx + 1..].trim();
        if !prefix.trim().is_empty() {
            if is_valid_math_hex_color(tail) {
                color = tail.to_string();
                rest = prefix.trim_end();
            } else if tail.eq_ignore_ascii_case("currentcolor") {
                color = "currentColor".to_string();
                rest = prefix.trim_end();
            }
        }
    }

    if let Some(pipe_idx) = rfind_unescaped_pipe(rest) {
        let prefix = &rest[..pipe_idx];
        let tail = rest[pipe_idx + 1..].trim();
        if !prefix.trim().is_empty() {
            if let Some(pt) = parse_font_pt_token(tail) {
                font_pt = pt;
                rest = prefix.trim_end();
            }
        }
    }

    (rest.trim().to_string(), font_pt, color)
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
        let (expr, font_pt, color) = parse_math_macro_payload(payload, default_pt);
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
            out.push_str(&fallback_styled_math(
                &sp.expr, sp.font_pt, &sp.color, is_raw_svg,
            ));
        } else if let Some(cached) = guard.get(&sp.expr) {
            out.push_str(&render_cached_math_svg(
                cached, sp.font_pt, &sp.color, is_raw_svg,
            ));
        } else {
            out.push_str(&fallback_styled_math(
                &sp.expr, sp.font_pt, &sp.color, is_raw_svg,
            ));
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
    let cwd = std::env::temp_dir();
    let mut dvi_probe = Command::new("dvisvgm");
    dvi_probe.arg("--version");
    let mut tex_probe = Command::new("latex");
    tex_probe.arg("--version");
    run_bounded_cmd(&mut dvi_probe, &cwd, TOOL_PROBE_TIMEOUT)
        && run_bounded_cmd(&mut tex_probe, &cwd, TOOL_PROBE_TIMEOUT)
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
        assert!(!is_safe_math_expr(r"\^^69nput{/etc/passwd}"));
        assert!(!is_safe_math_expr(r"x + ^^61"));
        assert!(!is_safe_math_expr("x + \u{0000}"));
        assert!(is_safe_math_expr(
            r"\mathcal{L}_{\mathrm{SimPO}}(\pi_\theta)"
        ));
    }

    #[test]
    fn find_math_macros_parses_trailing_options_from_right_preserving_pipes() {
        let src = concat!(
            "{{MATH:|x|}}",
            " {{MATH:P(y|x)}}",
            " {{MATH:P(y|x)|11.5|#1D4E6E}}",
            " {{MATH:P(y|x)|#0F172A}}",
            r" {{MATH:\|v\|_2 = \sqrt{x^2}|10}}",
            r" {{MATH:\|v\|_2}}",
        );
        let spans = find_math_macros(src, 8.5);
        assert_eq!(spans.len(), 6);

        assert_eq!(spans[0].expr, "|x|");
        assert!((spans[0].font_pt - 8.5).abs() < 1e-6);
        assert_eq!(spans[0].color, "currentColor");

        assert_eq!(spans[1].expr, "P(y|x)");
        assert!((spans[1].font_pt - 8.5).abs() < 1e-6);
        assert_eq!(spans[1].color, "currentColor");

        assert_eq!(spans[2].expr, "P(y|x)");
        assert!((spans[2].font_pt - 11.5).abs() < 1e-6);
        assert_eq!(spans[2].color, "#1D4E6E");

        assert_eq!(spans[3].expr, "P(y|x)");
        assert!((spans[3].font_pt - 8.5).abs() < 1e-6);
        assert_eq!(spans[3].color, "#0F172A");

        assert_eq!(spans[4].expr, r"\|v\|_2 = \sqrt{x^2}");
        assert!((spans[4].font_pt - 10.0).abs() < 1e-6);
        assert_eq!(spans[4].color, "currentColor");

        assert_eq!(spans[5].expr, r"\|v\|_2");
        assert!((spans[5].font_pt - 8.5).abs() < 1e-6);
    }

    #[test]
    fn raw_svg_mode_emits_svg_text_fallback_instead_of_html_span() {
        let svg = r##"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"><g>{{MATH:\input{x}|10|#1E293B}}</g></svg>"##;
        let out = expand_math_macros(svg);
        assert!(
            !out.contains("<span"),
            "raw SVG must not emit <span>: {out}"
        );
        assert!(
            out.contains(r##"<text class="fs-math-fb""##),
            "raw SVG must emit <text> fallback: {out}"
        );
        assert!(out.contains(r##"fill="#1E293B""##), "{out}");

        let html = r##"<div>{{MATH:\input{x}|10|#1E293B}}</div>"##;
        let html_out = expand_math_macros(html);
        assert!(
            html_out.contains(r##"<span class="fs-math-fb""##),
            "HTML mode should emit <span> fallback: {html_out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_bounded_cmd_isolates_and_reaps_process_group_on_timeout() {
        let tmp = MathTempDir::create().expect("temp dir");
        let pid_file = tmp.path.join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > \"{}\"; wait", pid_file.display());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let ok = run_bounded_cmd(&mut cmd, &tmp.path, Duration::from_millis(120));
        assert!(!ok, "timed-out subprocess must return false");

        if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(gc_pid) = raw_pid.trim().parse::<u32>() {
                std::thread::sleep(Duration::from_millis(60));
                let proc_path = format!("/proc/{gc_pid}");
                if Path::new("/proc").is_dir() {
                    assert!(
                        !Path::new(&proc_path).exists(),
                        "grandchild {gc_pid} must be reaped with its process group"
                    );
                }
            }
        }
    }
}
