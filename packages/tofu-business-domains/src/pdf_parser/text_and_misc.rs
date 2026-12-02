//! Pure-Rust PDF math blocks, markdown postprocessing, text assembly/guards,
//! page source classification, OCR TSV/inventory parsing, core metadata,
//! policy bounds, VLM batching/prompt/config helpers, and common version helpers.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::as_strict_i64;

const MATH_SYMBOLS: &str = "∑∏∫∂∇∆∀∃∈∉⊂⊃⊆⊇∪∩≤≥≠≈≡±∓×÷√∞∝∠°αβγδεζηθικλμνξπρσςτυφχψωΓΔΘΛΞΠΣΦΨΩ";
const MIN_PAGE_TEXT_CHARS: usize = 50;
const PDF_IMAGE_WIDTH_DEFAULT: i64 = 1024;

pub const VLM_SYSTEM_PROMPT: &str = "\
You are a precise document transcriber. Convert the provided PDF page image(s) into clean Markdown.

Rules:
- Preserve ALL text content faithfully — do not summarize or omit anything.
- Tables → Markdown pipe tables with header separators (| col | col |\\n|---|---|).
- Mathematical formulas:
  • Inline formulas → LaTeX in single dollars: $E = mc^2$
  • Display / block formulas → LaTeX in double dollars on their own lines:
    $$
    \\int_0^\\infty e^{-x^2} dx = \\frac{\\sqrt{\\pi}}{2}
    $$
  • Multi-line aligned equations → use \\\\begin{aligned}...\\\\end{aligned} inside $$.
- Tables MUST be transcribed as Markdown pipe tables — NEVER summarize a table into a
  single line or bracket notation.  Even if a table has colors, symbols (✓✗), or unusual
  formatting, reproduce every row and column faithfully as a pipe table.
- Figures / charts (NOT tables) → [Figure N: brief description of what it shows].
  A figure is an image, graph, or diagram — NOT a data table.
- Section headings → proper Markdown heading levels (# ## ###).
- Bullet / numbered lists → preserve as-is.
- Do NOT add commentary, explanation, or meta-text — output ONLY the transcribed Markdown.
- When content continues across page boundaries, just continue naturally without page markers.";

fn math_funcs_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(log|ln|exp|sin|cos|tan|lim|sup|inf|max|min|arg\s?max|arg\s?min|softmax|sigmoid|ReLU|tanh|det|tr|diag|Pr|E)\b").unwrap()
    })
}

fn math_ops_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[=<>≤≥≠≈]{1,2}").unwrap())
}

fn eq_pattern_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z_\\][A-Za-z_0-9\\(){}αβγδεθλμσφψω,\s]*\s*[=:].*[+\-*/∑∏∫()\[\]]")
            .unwrap()
    })
}

fn intro_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(defined as|given by|computed as|expressed as|written as|formulated as|equal to|where)\s*[:.]?\s*$").unwrap()
    })
}

fn eq_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\([\dA-Z]+\.?\d*\)\s*$").unwrap())
}

fn eq_num_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\([\dA-Z]+\.?\d*\)\s*$").unwrap())
}

fn func_eq_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z_0-9·]*\(.*\)\s*=").unwrap())
}

fn cont_kw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(where|s\.?t\.?|subject\s+to|for\s+all|such\s+that)\b").unwrap()
    })
}

fn standalone_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\d{1,5}\s*$").unwrap())
}

fn leading_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d{1,5})([ \t]{2,})(.*)").unwrap())
}

fn triple_nl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").unwrap())
}

fn double_bold_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\*{4,}(.+?)\*{4,}").unwrap())
}

fn vlm_open_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^```(?:markdown)?\s*\n").unwrap())
}

fn vlm_close_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n```\s*$").unwrap())
}

fn ocr_lang_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_+]+$").unwrap())
}

fn format_commas_u64(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn is_math_line(stripped: &str, prev_line: &str) -> bool {
    let clen = stripped.chars().count();
    if clen <= 3
        || stripped.starts_with('|')
        || stripped.starts_with('#')
        || stripped.starts_with("$$")
    {
        return false;
    }
    let has_symbols = stripped.chars().any(|c| MATH_SYMBOLS.contains(c));
    let has_funcs = math_funcs_re().is_match(stripped);
    let has_ops = math_ops_re().is_match(stripped);
    let has_eq_pattern = eq_pattern_re().is_match(stripped);
    let has_eq_num = eq_num_re().is_match(stripped);
    let is_degraded = stripped.chars().filter(|&c| c == '·').count() >= 2 && has_ops;
    let has_func_eq = func_eq_re().is_match(stripped);

    if has_symbols && has_ops {
        return true;
    }
    if is_degraded {
        return true;
    }
    if has_func_eq && has_funcs {
        return true;
    }
    if has_eq_pattern && (has_funcs || has_symbols) {
        return true;
    }
    if !prev_line.is_empty()
        && intro_line_re().is_match(prev_line)
        && has_ops
        && (has_funcs || has_symbols || has_eq_pattern || has_func_eq)
    {
        return true;
    }
    if has_eq_num && has_ops && clen > 10 {
        return true;
    }
    false
}

fn is_formula_continuation(stripped: &str) -> bool {
    let clen = stripped.chars().count();
    if clen <= 1
        || stripped.starts_with('|')
        || stripped.starts_with('#')
        || stripped.starts_with("$$")
    {
        return false;
    }
    if let Some(first) = stripped.chars().next() {
        if "+-=×·&≤≥≠≈∈⊂⊃∀∃\\".contains(first) {
            return true;
        }
    }
    if cont_kw_re().is_match(stripped) {
        return true;
    }
    let math_chars = stripped
        .chars()
        .filter(|&c| MATH_SYMBOLS.contains(c) || "=+-*/()[]{}^_".contains(c))
        .count();
    if clen > 3 && (math_chars as f64) / (clen as f64) > 0.20 {
        return true;
    }
    if eq_num_start_re().is_match(stripped) && clen < 15 {
        return true;
    }
    false
}

pub fn postprocess_math_blocks(md_text: &str) -> String {
    let lines: Vec<&str> = md_text.split('\n').collect();
    let n = lines.len();
    let mut result: Vec<String> = Vec::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let line = lines[i];
        let stripped = line.trim();
        let prev_stripped = if i > 0 { lines[i - 1].trim() } else { "" };
        if is_math_line(stripped, prev_stripped) {
            let mut block_lines = vec![stripped.to_owned()];
            let mut eq_label = String::new();
            if let Some(m) = eq_num_re().find(stripped) {
                eq_label = format!("  {}", m.as_str());
                block_lines[0] = eq_num_re().replace_all(stripped, "").trim().to_owned();
            }
            let mut j = i + 1;
            while j < n {
                let next_s = lines[j].trim();
                if next_s.is_empty() {
                    if j + 1 < n {
                        let peek = lines[j + 1].trim();
                        if is_math_line(peek, "") || is_formula_continuation(peek) {
                            block_lines.push(String::new());
                            j += 1;
                            continue;
                        }
                    }
                    break;
                }
                let prev_in_block = block_lines.last().map(String::as_str).unwrap_or("");
                if is_formula_continuation(next_s) || is_math_line(next_s, prev_in_block) {
                    let mut pushed = next_s.to_owned();
                    if eq_label.is_empty() {
                        if let Some(m2) = eq_num_re().find(next_s) {
                            eq_label = format!("  {}", m2.as_str());
                            pushed = eq_num_re().replace_all(next_s, "").trim().to_owned();
                        }
                    }
                    block_lines.push(pushed);
                    j += 1;
                } else {
                    break;
                }
            }
            let formula = block_lines.join("\n");
            result.push(String::new());
            result.push(format!("$$ {formula} $${eq_label}"));
            result.push(String::new());
            i = j;
        } else {
            result.push(line.to_owned());
            i += 1;
        }
    }
    result.join("\n")
}

pub fn strip_manuscript_line_numbers(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let non_blank: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_blank.len() < 10 {
        return text.to_owned();
    }
    let num_count = non_blank
        .iter()
        .filter(|l| standalone_num_re().is_match(l))
        .count();
    if (num_count as f64) / (non_blank.len() as f64) > 0.15 {
        return lines
            .into_iter()
            .filter(|l| !standalone_num_re().is_match(l))
            .collect::<Vec<_>>()
            .join("\n");
    }

    let mut nums: Vec<i64> = Vec::new();
    for l in &non_blank {
        if let Some(caps) = leading_num_re().captures(l) {
            if !caps.get(3).map_or("", |m| m.as_str()).trim().is_empty() {
                if let Ok(n) = caps.get(1).unwrap().as_str().parse::<i64>() {
                    nums.push(n);
                }
            }
        }
    }
    let leading_ratio = (nums.len() as f64) / (non_blank.len() as f64);
    if leading_ratio > 0.25 && nums.len() >= 5 {
        let increments = nums
            .windows(2)
            .filter(|w| w[1] > w[0] && w[1] - w[0] <= 3)
            .count();
        let seq_ratio = (increments as f64) / ((nums.len() - 1).max(1) as f64);
        if seq_ratio > 0.4 {
            let cleaned: Vec<&str> = lines
                .into_iter()
                .map(|l| {
                    if let Some(caps) = leading_num_re().captures(l) {
                        let rest = caps.get(3).map_or("", |m| m.as_str());
                        if !rest.trim().is_empty() {
                            return rest;
                        }
                    }
                    l
                })
                .collect();
            return cleaned.join("\n");
        }
    }
    text.to_owned()
}

pub fn cleanup_markdown(md_text: &str) -> String {
    let collapsed = triple_nl_re().replace_all(md_text, "\n\n");
    double_bold_re()
        .replace_all(&collapsed, "**$1**")
        .into_owned()
}

pub fn truncate_with_marker(text: &str, limit: usize, marker: &str) -> String {
    let bounded = limit.max(1);
    let rendered = format!("\n[{marker}]");
    let rlen = rendered.chars().count();
    if rlen >= bounded {
        return rendered.chars().take(bounded).collect();
    }
    let prefix: String = text.chars().take(bounded - rlen).collect();
    format!("{prefix}{rendered}")
}

fn classify_page_text_impl(
    page_index: i64,
    text: &str,
    text_blocks: Option<i64>,
    text_coverage: f64,
) -> Value {
    let characters = text.chars().filter(|c| !c.is_whitespace()).count();
    let blocks = match text_blocks {
        None => {
            if text.trim().is_empty() {
                0
            } else {
                1
            }
        }
        Some(b) => b.max(0) as usize,
    };
    let coverage = text_coverage.clamp(0.0, 1.0);
    let (kind, reason) = if characters == 0 {
        ("scanned", "no extractable text layer".to_owned())
    } else if characters < MIN_PAGE_TEXT_CHARS {
        (
            "scanned",
            format!("only {characters} extractable characters; minimum is {MIN_PAGE_TEXT_CHARS}"),
        )
    } else if blocks < 1 {
        ("scanned", "text characters without a text block".to_owned())
    } else {
        (
            "born_digital",
            format!("{characters} extractable characters in {blocks} block(s)"),
        )
    };
    json!({
        "page_index": page_index,
        "kind": kind,
        "text_chars": characters,
        "text_blocks": blocks,
        "text_coverage": coverage,
        "reason": reason,
    })
}

fn route_sources(sources: Vec<Value>) -> Value {
    let mut born = Vec::new();
    let mut scanned = Vec::new();
    for s in &sources {
        let idx = s["page_index"].as_i64().unwrap_or(0);
        if s["kind"].as_str() == Some("born_digital") {
            born.push(json!(idx));
        } else {
            scanned.push(json!(idx));
        }
    }
    json!({
        "pages": sources,
        "born_digital_pages": born,
        "scanned_pages": scanned,
    })
}

fn parse_int_or_zero(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Bool(b) => {
            if *b {
                1
            } else {
                0
            }
        }
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "pdf_postprocess_math_blocks" => {
            let md = payload.get("md_text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(postprocess_math_blocks(md)))
        }
        "pdf_strip_manuscript_line_numbers" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(strip_manuscript_line_numbers(text)))
        }
        "pdf_cleanup_markdown" => {
            let md = payload.get("md_text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(cleanup_markdown(md)))
        }
        "pdf_text_truncate_with_marker" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1) as usize;
            let marker = payload.get("marker").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(truncate_with_marker(text, limit, marker)))
        }
        "pdf_text_clean_page" => {
            let page_md = payload.get("page_md").and_then(Value::as_str).unwrap_or("");
            let raw_page = payload.get("raw_page").and_then(Value::as_str);
            let max_chars = payload
                .get("max_page_chars")
                .and_then(Value::as_u64)
                .unwrap_or(32_000) as usize;
            let max_ratio = payload
                .get("max_ratio")
                .and_then(Value::as_u64)
                .unwrap_or(8) as usize;

            let md_len = page_md.chars().count();
            let mut used_raw = false;
            let selected = if let Some(rp) = raw_page.filter(|s| !s.is_empty()) {
                let raw_len = rp.chars().count();
                if md_len > max_chars.max(raw_len.saturating_mul(max_ratio)) {
                    used_raw = true;
                    rp
                } else {
                    page_md
                }
            } else {
                page_md
            };
            let cleaned = cleanup_markdown(&postprocess_math_blocks(
                &strip_manuscript_line_numbers(selected),
            ));
            Ok(json!({
                "text": cleaned,
                "used_raw": used_raw,
                "md_len": md_len,
            }))
        }
        "pdf_text_assemble" => {
            let parts: Vec<&str> = payload
                .get("parts")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let sep = payload
                .get("separator")
                .and_then(Value::as_str)
                .unwrap_or("\n\n");
            let collapse_nl = payload
                .get("collapse_newlines")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let limit = payload.get("limit").and_then(Value::as_u64);
            let pages_to_process = payload
                .get("pages_to_process")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total_pages = payload
                .get("total_pages")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut char_truncated = payload
                .get("char_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let range_reason = payload
                .get("range_reason")
                .and_then(Value::as_str)
                .unwrap_or("by the caller range");

            let mut text = parts.join(sep);
            if collapse_nl {
                text = triple_nl_re().replace_all(&text, "\n\n").into_owned();
            }
            if let Some(lim) = limit {
                if (text.chars().count() as u64) > lim {
                    char_truncated = true;
                }
                if char_truncated {
                    let marker = format!(
                        "PDF text truncated at {} characters by the resource budget",
                        format_commas_u64(lim)
                    );
                    text = truncate_with_marker(&text, lim as usize, &marker);
                } else if pages_to_process < total_pages {
                    let marker = format!(
                        "PDF truncated after {} of {} pages {range_reason}",
                        format_commas_u64(pages_to_process),
                        format_commas_u64(total_pages)
                    );
                    text = truncate_with_marker(&text, lim as usize, &marker);
                }
            } else if pages_to_process < total_pages {
                let marker = format!(
                    "PDF truncated after {} of {} pages {range_reason}",
                    format_commas_u64(pages_to_process),
                    format_commas_u64(total_pages)
                );
                text.push_str(&format!("\n[{marker}]"));
            }
            Ok(json!({
                "text": text,
                "char_truncated": char_truncated,
            }))
        }
        "pdf_classify_page_text" => {
            let pidx = payload
                .get("page_index")
                .and_then(as_strict_i64)
                .filter(|&v| v >= 0)
                .ok_or_else(|| {
                    RpcError::value_error("page_index must be a non-negative integer")
                })?;
            let text = payload.get("text").and_then(Value::as_str).ok_or_else(|| {
                RpcError::type_error("text must be the extractor string for this page")
            })?;
            let blocks = payload.get("text_blocks").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
                }
            });
            let cov = payload
                .get("text_coverage")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(classify_page_text_impl(pidx, text, blocks, cov))
        }
        "pdf_classify_page_blocks" => {
            let pages = payload
                .get("pages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut out = Vec::with_capacity(pages.len());
            for (idx, p) in pages.iter().enumerate() {
                let page_index = p
                    .get("page_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(idx as i64);
                let width = p.get("width").and_then(Value::as_f64).unwrap_or(0.0);
                let height = p.get("height").and_then(Value::as_f64).unwrap_or(0.0);
                let text = p.get("text").and_then(Value::as_str).unwrap_or("");
                let page_area = width * height;
                let mut block_count = 0i64;
                let mut covered = 0.0_f64;
                if let Some(blocks) = p.get("blocks").and_then(Value::as_array) {
                    for b in blocks {
                        let Some(arr) = b.as_array() else {
                            continue;
                        };
                        if arr.len() < 7 {
                            continue;
                        }
                        if arr[6].as_i64() != Some(0) {
                            continue;
                        }
                        let btext = arr[4].as_str().unwrap_or("");
                        if btext.trim().is_empty() {
                            continue;
                        }
                        block_count += 1;
                        let x0 = arr[0].as_f64().unwrap_or(0.0);
                        let y0 = arr[1].as_f64().unwrap_or(0.0);
                        let x1 = arr[2].as_f64().unwrap_or(0.0);
                        let y1 = arr[3].as_f64().unwrap_or(0.0);
                        covered += (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
                    }
                }
                let cov = if page_area > 0.0 {
                    covered / page_area
                } else {
                    0.0
                };
                out.push(classify_page_text_impl(
                    page_index,
                    text,
                    Some(block_count),
                    cov,
                ));
            }
            Ok(Value::Array(out))
        }
        "pdf_classify_structure" => {
            let pages = payload
                .get("structure")
                .and_then(|s| s.get("pages"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut sources = Vec::with_capacity(pages.len());
            for (i, page) in pages.iter().enumerate() {
                let page_index = page
                    .get("page_number")
                    .and_then(Value::as_i64)
                    .unwrap_or(i as i64);
                let text = page.get("text").and_then(Value::as_str).unwrap_or("");
                let w = page.get("width").and_then(Value::as_f64).unwrap_or(0.0);
                let h = page.get("height").and_then(Value::as_f64).unwrap_or(0.0);
                let page_area = w * h;
                let mut block_count = 0i64;
                let mut covered = 0.0_f64;
                if let Some(blocks) = page.get("blocks").and_then(Value::as_array) {
                    for b in blocks {
                        let kind = b.get("kind").and_then(Value::as_str).unwrap_or("");
                        if kind == "figure" || kind == "table" {
                            continue;
                        }
                        if b.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .is_empty()
                        {
                            continue;
                        }
                        block_count += 1;
                        if let Some(bb) = b.get("bbox").and_then(Value::as_array) {
                            if bb.len() == 4 {
                                let x0 = bb[0].as_f64().unwrap_or(0.0);
                                let y0 = bb[1].as_f64().unwrap_or(0.0);
                                let x1 = bb[2].as_f64().unwrap_or(0.0);
                                let y1 = bb[3].as_f64().unwrap_or(0.0);
                                covered += (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
                            }
                        }
                    }
                }
                let cov = if page_area > 0.0 {
                    covered / page_area
                } else {
                    0.0
                };
                if page.get("supported").and_then(Value::as_bool) == Some(false) {
                    let reason = page
                        .get("unsupported_reason")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("extractor reported no usable text layer");
                    sources.push(json!({
                        "page_index": page_index,
                        "kind": "scanned",
                        "text_chars": text.chars().filter(|c| !c.is_whitespace()).count(),
                        "text_blocks": block_count,
                        "text_coverage": cov.min(1.0),
                        "reason": reason,
                    }));
                } else {
                    sources.push(classify_page_text_impl(
                        page_index,
                        text,
                        Some(block_count),
                        cov,
                    ));
                }
            }
            Ok(route_sources(sources))
        }
        "pdf_route_pages" => {
            let pages = payload
                .get("pages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(route_sources(pages))
        }
        "pdf_routing_report" => {
            let pages = payload
                .get("pages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let born = payload
                .get("born_digital_pages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let scanned = payload
                .get("scanned_pages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let has_scanned = !scanned.is_empty();
            let page_rows: Vec<Value> = pages
                .iter()
                .map(|p| {
                    let pidx = p["page_index"].as_i64().unwrap_or(0);
                    let is_bd = p["kind"].as_str() == Some("born_digital");
                    json!({
                        "page": pidx + 1,
                        "pageIndex": pidx,
                        "kind": p["kind"],
                        "status": if is_bd { "ready" } else { "scanned_unsupported" },
                        "textChars": p["text_chars"],
                        "textBlocks": p["text_blocks"],
                        "textCoverage": p["text_coverage"],
                        "reason": p["reason"],
                    })
                })
                .collect();
            Ok(json!({
                "status": if has_scanned { "scanned_unsupported" } else { "ready" },
                "bornDigitalPages": born,
                "scannedPages": scanned,
                "scannedStatus": if has_scanned { json!("scanned_unsupported") } else { Value::Null },
                "pages": page_rows,
            }))
        }
        "pdf_require_translation_text" => {
            let is_bd = payload
                .get("is_born_digital")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let page_index = payload
                .get("page_index")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if !is_bd {
                return Ok(json!({
                    "ok": false,
                    "error_kind": "scanned",
                    "page_index": page_index,
                    "reason": "page has no sufficient extractable text layer; reported as scanned_unsupported",
                }));
            }
            let text_opt = payload.get("text").and_then(Value::as_str);
            if text_opt.is_none_or(|s| s.trim().is_empty()) {
                return Ok(json!({
                    "ok": false,
                    "error_kind": "empty",
                    "page_index": page_index,
                    "status": "empty_source",
                    "reason": "born-digital page produced no translation source text",
                }));
            }
            Ok(json!({"ok": true, "text": text_opt.unwrap()}))
        }
        "pdf_ocr_validate_language" => {
            let lang = payload.get("language").and_then(Value::as_str);
            let ok = lang.is_some_and(|l| ocr_lang_re().is_match(l));
            if !ok {
                return Err(RpcError::value_error(
                    "language must be a Tesseract language code",
                ));
            }
            Ok(Value::Bool(true))
        }
        "pdf_ocr_parse_inventory" => {
            let binary = payload.get("binary").cloned().unwrap_or(Value::Null);
            let version_rc = payload
                .get("version_returncode")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let version_text = payload
                .get("version_stdout")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lang_text = payload
                .get("langs_stdout")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tessdata = payload
                .get("tessdata_prefix")
                .and_then(Value::as_str)
                .unwrap_or("");

            let first_line = version_text.lines().next().unwrap_or("").trim();
            let version = first_line
                .strip_prefix("tesseract ")
                .unwrap_or(first_line)
                .trim()
                .to_owned();
            let leptonica = version_text
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("leptonica"))
                .unwrap_or("")
                .to_owned();
            let languages: Vec<Value> = lang_text
                .lines()
                .skip(1)
                .map(str::trim)
                .filter(|l| !l.is_empty() && *l != "*")
                .map(|l| Value::String(l.to_owned()))
                .collect();
            Ok(json!({
                "available": version_rc == 0,
                "binary": binary,
                "version": version,
                "leptonica": leptonica,
                "languages": languages,
                "tessdataPrefix": tessdata,
            }))
        }
        "pdf_ocr_parse_tsv" => {
            let text = payload.get("tsv").and_then(Value::as_str).unwrap_or("");
            type Key = (i64, i64, i64, i64);
            type WordRow = (i64, i64, i64, i64, Option<f64>, String);
            let mut order: Vec<Key> = Vec::new();
            let mut grouped: HashMap<Key, Vec<WordRow>> = HashMap::new();
            for row in text.lines() {
                let cols: Vec<&str> = row.split('\t').collect();
                if cols.len() < 12 || cols[0] != "5" {
                    continue;
                }
                let word = cols[11..].join("\t").trim().to_owned();
                if word.is_empty() {
                    continue;
                }
                let Ok(k1) = cols[1].parse::<i64>() else {
                    continue;
                };
                let Ok(k2) = cols[2].parse::<i64>() else {
                    continue;
                };
                let Ok(k3) = cols[3].parse::<i64>() else {
                    continue;
                };
                let Ok(k4) = cols[4].parse::<i64>() else {
                    continue;
                };
                let Ok(l) = cols[6].parse::<i64>() else {
                    continue;
                };
                let Ok(t) = cols[7].parse::<i64>() else {
                    continue;
                };
                let Ok(w) = cols[8].parse::<i64>() else {
                    continue;
                };
                let Ok(h) = cols[9].parse::<i64>() else {
                    continue;
                };
                let conf = cols[10].parse::<f64>().ok().filter(|&c| c >= 0.0);
                let key = (k1, k2, k3, k4);
                if !grouped.contains_key(&key) {
                    order.push(key);
                }
                grouped
                    .entry(key)
                    .or_default()
                    .push((l, t, w, h, conf, word));
            }
            let mut blocks = Vec::with_capacity(order.len());
            for key in order {
                let rows = &grouped[&key];
                let left = rows.iter().map(|r| r.0).min().unwrap_or(0) as f64;
                let top = rows.iter().map(|r| r.1).min().unwrap_or(0) as f64;
                let right = rows.iter().map(|r| r.0 + r.2).max().unwrap_or(0) as f64;
                let bottom = rows.iter().map(|r| r.1 + r.3).max().unwrap_or(0) as f64;
                let confs: Vec<f64> = rows.iter().filter_map(|r| r.4).collect();
                let confidence = if confs.is_empty() {
                    0.0
                } else {
                    confs.iter().sum::<f64>() / (confs.len() as f64)
                };
                let line_text = rows
                    .iter()
                    .map(|r| r.5.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                blocks.push(json!({
                    "text": line_text,
                    "bbox": [left, top, right, bottom],
                    "confidence": confidence,
                    "page_number": key.0,
                    "block_number": key.1,
                    "line_number": key.3,
                }));
            }
            Ok(Value::Array(blocks))
        }
        "pdf_core_compute_metadata" => {
            let total_pages = payload
                .get("total_pages")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let page_limit = payload
                .get("page_limit")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let text_pages_done = payload
                .get("text_pages_done")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let text_len = payload.get("text_len").and_then(Value::as_u64).unwrap_or(0);
            let text_tail = payload
                .get("text_tail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let max_chars = payload.get("max_chars").and_then(Value::as_u64);
            let extractor = payload
                .get("extractor")
                .and_then(Value::as_str)
                .unwrap_or("");
            let pymupdf4llm_ok = payload
                .get("pymupdf4llm_ok")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pymupdf4llm_reason = payload
                .get("pymupdf4llm_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            let image_limit = payload.get("image_limit").cloned().unwrap_or(Value::Null);
            let image_width = payload
                .get("image_width")
                .and_then(Value::as_u64)
                .unwrap_or(1024);

            let pages_to_process = if page_limit > 0 {
                total_pages.min(page_limit)
            } else {
                total_pages
            };
            let processed_base = if text_pages_done > 0 {
                text_pages_done
            } else {
                pages_to_process
            };
            let processed_pages = total_pages.min(pages_to_process).min(processed_base.max(1));
            let truncated = total_pages > pages_to_process
                || text_pages_done < pages_to_process
                || max_chars.is_some_and(|mc| text_len >= mc)
                || text_tail.contains("resource budget]")
                || text_tail.contains("…truncated at");
            let avg_chars = (text_len as f64) / (processed_pages.max(1) as f64);
            let is_scanned = avg_chars < 50.0;
            let method = match extractor {
                "pymupdf4llm" | "pymupdf4llm-partial" => "pymupdf4llm",
                "docling" => "docling",
                "pymupdf-raw" => "pymupdf_raw",
                _ => {
                    if pymupdf4llm_ok {
                        "pymupdf4llm"
                    } else {
                        "pymupdf_raw"
                    }
                }
            };
            let mut warnings: Vec<&str> = Vec::new();
            if is_scanned {
                warnings.push("PDF appears scanned / image-only; text may be incomplete.");
            }
            if !pymupdf4llm_ok {
                if pymupdf4llm_reason.starts_with("version") {
                    warnings.push(
                        "pymupdf4llm unavailable (version/ABI mismatch); tables/headers not preserved.",
                    );
                } else {
                    warnings.push("pymupdf4llm not installed; tables/headers not preserved.");
                }
            } else if extractor == "pymupdf4llm-partial" {
                warnings.push(
                    "Some PDF pages required raw-text fallback; most Markdown structure was preserved.",
                );
            }
            if truncated {
                warnings.push(
                    "PDF extraction reached its page or text resource budget; the returned text is an explicit bounded prefix.",
                );
            }
            Ok(json!({
                "pages_to_process": pages_to_process,
                "processed_pages": processed_pages,
                "truncated": truncated,
                "is_scanned": is_scanned,
                "method": method,
                "warnings": warnings,
                "limits": {
                    "maxPages": page_limit,
                    "maxTextChars": max_chars.unwrap_or(0),
                    "maxImages": image_limit,
                    "maxImageWidth": image_width,
                },
            }))
        }
        "pdf_policy_parse_timeout" => {
            let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(json!(0));
            }
            let val = trimmed.parse::<i64>().map_err(|_| {
                RpcError::value_error("TOFU_PDF_PARSE_TIMEOUT must be a nonnegative integer")
            })?;
            if val < 0 {
                return Err(RpcError::value_error(
                    "TOFU_PDF_PARSE_TIMEOUT must be a nonnegative integer",
                ));
            }
            Ok(json!(val))
        }
        "pdf_policy_bounds" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let val = payload.get("requested").unwrap_or(&Value::Null);
            match kind {
                "pages" => Ok(json!(parse_int_or_zero(val).max(0))),
                "text_chars" => {
                    let n = parse_int_or_zero(val);
                    if n <= 0 {
                        Ok(Value::Null)
                    } else {
                        Ok(json!(n))
                    }
                }
                "image_count" => {
                    if val.is_null() {
                        Ok(Value::Null)
                    } else {
                        Ok(json!(parse_int_or_zero(val).max(0)))
                    }
                }
                "image_width" => {
                    let n = parse_int_or_zero(val);
                    Ok(json!(if n <= 0 { PDF_IMAGE_WIDTH_DEFAULT } else { n }))
                }
                _ => Err(RpcError::value_error("unknown policy bound kind")),
            }
        }
        "pdf_vlm_system_prompt" => Ok(Value::String(VLM_SYSTEM_PROMPT.to_owned())),
        "pdf_vlm_parse_env_int" => {
            let raw = payload.get("raw").and_then(Value::as_str);
            let default = payload.get("default").and_then(Value::as_i64).unwrap_or(0);
            let lo = payload.get("lo").and_then(Value::as_i64).unwrap_or(1);
            let hi = payload
                .get("hi")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            let Some(s) = raw.filter(|s| !s.is_empty()) else {
                return Ok(json!({"value": default, "invalid": false}));
            };
            match s.trim().parse::<i64>() {
                Ok(v) => Ok(json!({"value": v.clamp(lo, hi), "invalid": false})),
                Err(_) => Ok(json!({"value": default, "invalid": true})),
            }
        }
        "pdf_vlm_plan_batches" => {
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
            let batch_pages = payload
                .get("batch_pages")
                .and_then(Value::as_u64)
                .unwrap_or(4)
                .max(1) as usize;
            let models: Vec<&str> = payload
                .get("models")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut batches = Vec::new();
            let mut i = 0usize;
            while i < total {
                let end = (i + batch_pages).min(total);
                let idx = batches.len();
                let label = if end > i + 1 {
                    format!("p.{}-{end}", i + 1)
                } else {
                    format!("p.{}", i + 1)
                };
                let m = if models.is_empty() {
                    ""
                } else {
                    models[idx % models.len()]
                };
                batches.push(json!([idx, i, end, label, m]));
                i += batch_pages;
            }
            Ok(Value::Array(batches))
        }
        "pdf_vlm_strip_fences" => {
            let md = payload.get("md").and_then(Value::as_str).unwrap_or("");
            let s1 = vlm_open_fence_re().replace(md, "");
            let s2 = vlm_close_fence_re().replace(&s1, "");
            Ok(Value::String(s2.trim().to_owned()))
        }
        "pdf_vlm_call_timeout" => {
            let n = payload
                .get("num_pages")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            Ok(json!((60 + 30 * n).min(480)))
        }
        "pdf_vlm_find_tasks" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let filename = payload
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut matches: Vec<(f64, Value)> = Vec::new();
            for item in tasks {
                let uid = item.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let fname = item.get("filename").and_then(Value::as_str).unwrap_or("");
                if uid == owner && fname == filename {
                    let created = item.get("created").and_then(Value::as_f64).unwrap_or(0.0);
                    matches.push((
                        created,
                        json!({
                            "taskId": item["taskId"],
                            "status": item["status"],
                            "progress": item["progress"],
                            "filename": fname,
                            "created": item["created"],
                            "error": item.get("error").cloned().unwrap_or(Value::Null),
                        }),
                    ));
                }
            }
            matches.sort_by(|a, b| b.0.total_cmp(&a.0));
            Ok(Value::Array(matches.into_iter().map(|(_, v)| v).collect()))
        }
        "pdf_vlm_expired_task_ids" => {
            let tasks = payload
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let ttl = payload.get("ttl").and_then(Value::as_f64).unwrap_or(1800.0);
            let terminal: HashSet<&str> = ["done", "error"].into_iter().collect();
            let mut remove = Vec::new();
            for item in tasks {
                let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                if !terminal.contains(status) {
                    continue;
                }
                let ts = item
                    .get("finished")
                    .and_then(Value::as_f64)
                    .filter(|&v| v != 0.0)
                    .or_else(|| item.get("created").and_then(Value::as_f64))
                    .unwrap_or(0.0);
                if now - ts > ttl {
                    if let Some(tid) = item.get("taskId").and_then(Value::as_str) {
                        remove.push(Value::String(tid.to_owned()));
                    }
                }
            }
            Ok(Value::Array(remove))
        }
        "pdf_common_diagnose_failure" => {
            let exc_str = payload.get("exc").and_then(Value::as_str).unwrap_or("");
            let installed = payload
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prefix = if installed {
                "version/ABI mismatch"
            } else {
                "not installed"
            };
            Ok(Value::String(format!("{prefix}: {exc_str}")))
        }
        "pdf_common_parser_version" => {
            let tag = payload
                .get("extractor")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if tag.is_empty() || tag == "error" {
                return Ok(json!({"result": "", "package": Value::Null}));
            }
            let (pkg, canon) = match tag {
                "pymupdf4llm" => ("pymupdf4llm", "pymupdf4llm"),
                "pymupdf4llm-partial" => ("pymupdf4llm", "pymupdf4llm-partial"),
                "pymupdf-raw" | "pymupdf_raw" => ("pymupdf", "pymupdf-raw"),
                "docling" => ("docling", "docling"),
                _ => return Ok(json!({"result": tag, "package": Value::Null})),
            };
            if let Some(ver) = payload.get("version").and_then(Value::as_str) {
                let v = if ver.is_empty() { "?" } else { ver };
                return Ok(json!({"result": format!("{canon}-{v}"), "package": pkg}));
            }
            Ok(json!({"result": Value::Null, "package": pkg, "canonical": canon}))
        }
        "pdf_resize_sniff_media_type" => {
            let head: Vec<u8> = payload
                .get("head")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_u64().map(|n| n as u8))
                        .collect()
                })
                .unwrap_or_default();
            let mt = if head.len() >= 2 && head[0] == 0xff && head[1] == 0xd8 {
                "image/jpeg"
            } else if head.len() >= 4 && &head[0..4] == b"\x89PNG" {
                "image/png"
            } else if head.len() >= 4 && (&head[0..4] == b"RIFF" || &head[0..4] == b"WEBP") {
                "image/webp"
            } else {
                "image/png"
            };
            Ok(Value::String(mt.to_owned()))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown pdf_parser op: {op}"
        ))),
    }
}
