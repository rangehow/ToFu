//! TeX bad-box parsing, compiler log diagnostics, academic source quality rules,
//! poppler font/image-DPI parsers, offline SyncTeX decoder & layout queries, and
//! source-record path validation.
//!
//! Replaces pure-domain logic from:
//! - `packages/tofu-paper/src`
//! - `packages/tofu-paper/src` (`_diagnostic_code`, `_diagnostics`, `overfull_diagnostics`)
//! - `packages/tofu-paper/src` (all pure TeX source rules, poppler parsers, report formatter)
//! - `packages/tofu-paper/src` (fonts.conf XML, log/geometry/MediaBox/SyncTeX/section map)
//! - `packages/tofu-paper/src` (forward/inverse location)
//! - `packages/tofu-paper/src` (section rows + end fullness)
//! - `packages/tofu-paper/src` (source path validation + manifest digest)

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{PaperError, PaperResult};

// ── Path resolution helper matching Python `Path.resolve(strict=False)` ──

fn resolve_non_strict(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.as_os_str().is_empty() {
        if let Ok(canon) = std::fs::canonicalize(&existing) {
            existing = canon;
            break;
        }
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
            existing.pop();
        } else {
            break;
        }
    }
    for part in tail.into_iter().rev() {
        existing.push(part);
    }
    // Lexically normalize `.` and `..`.
    let mut normalized = PathBuf::new();
    for comp in existing.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn diagnostic_file(raw: &str, source_root: Option<&str>, base_dir: Option<&str>) -> String {
    let trimmed = raw.trim();
    if let Some(sr) = source_root {
        let mut candidate = PathBuf::from(trimmed);
        if !candidate.is_absolute() {
            if let Some(bd) = base_dir {
                candidate = Path::new(bd).join(&candidate);
            }
        }
        let resolved_cand = resolve_non_strict(&candidate);
        let resolved_root = resolve_non_strict(Path::new(sr));
        if let Ok(rel) = resolved_cand.strip_prefix(&resolved_root) {
            let posix = rel.to_string_lossy().replace('\\', "/");
            return posix.chars().take(512).collect();
        }
    }
    let stripped = trimmed.strip_prefix("./").unwrap_or(trimmed);
    stripped.chars().take(512).collect()
}

// ── Badboxes (packages/tofu-paper/src) ───────────────────────────────

fn overfull_record_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^Overfull \\([hv])box \(([\d.]+)pt too (?:wide|high)\) (?:in (paragraph|alignment) at lines (\d+)--(\d+)|(detected) at line (\d+)|(has occurred while \\output is active))",
        )
        .expect("static regex")
    })
}

fn file_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(|\)").expect("static regex"))
}

fn opened_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^"?([^\s()"]+)"#).expect("static regex"))
}

fn track_files(line: &str, stack: &mut Vec<String>) {
    for m in file_token_re().find_iter(line) {
        if m.as_str() == ")" {
            stack.pop();
            continue;
        }
        let rest = &line[m.end()..];
        if let Some(caps) = opened_file_re().captures(rest) {
            stack.push(caps[1].to_string());
        } else {
            stack.push(String::new());
        }
    }
}

fn current_tex(stack: &[String]) -> String {
    stack
        .iter()
        .rev()
        .find(|name| name.ends_with(".tex") || name.ends_with(".ltx"))
        .cloned()
        .unwrap_or_default()
}

pub fn overfull_boxes(log_text: &str) -> Vec<Value> {
    let mut boxes: Vec<Value> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut in_box_text = false;

    for line in log_text.lines() {
        if in_box_text {
            in_box_text = !line.trim().is_empty();
            continue;
        }
        let Some(caps) = overfull_record_re().captures(line) else {
            track_files(line, &mut stack);
            continue;
        };
        let (where_str, lines_val) = if let Some(w) = caps.get(3) {
            let a: i64 = caps[4].parse().unwrap_or(0);
            let b: i64 = caps[5].parse().unwrap_or(0);
            (w.as_str(), json!([a, b]))
        } else if caps.get(6).is_some() {
            let ln: i64 = caps[7].parse().unwrap_or(0);
            ("detected", json!([ln, ln]))
        } else {
            ("output", Value::Null)
        };
        let amount_pt: f64 = caps[2].parse().unwrap_or(0.0);
        boxes.push(json!({
            "box": format!("{}box", &caps[1]),
            "amount_pt": amount_pt,
            "where": where_str,
            "lines": lines_val,
            "file": current_tex(&stack),
            "record": &caps[0],
        }));
        in_box_text = true;
    }
    boxes
}

// ── Compiler log diagnostics (packages/tofu-paper/src) ───────────────

fn file_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<file>(?:\.{1,2}[/\\]|/|[A-Za-z]:[\\/])[^\n:()]+?):(?P<line>[1-9][0-9]*):(?P<message>.*)$")
            .expect("static regex")
    })
}

fn on_input_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bon input line ([1-9][0-9]*)\b").expect("static regex"))
}

fn log_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^l\.([1-9][0-9]*)\b").expect("static regex"))
}

fn missing_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"File `([^']+)' not found").expect("static regex"))
}

fn citation_undef_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Citation `([^']+)' .*undefined").expect("static regex"))
}

fn reference_undef_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Reference `([^']+)' .*undefined").expect("static regex"))
}

pub fn diagnostic_code(severity: &str, message: &str) -> &'static str {
    if severity == "warning" {
        if citation_undef_re().is_match(message) {
            return "undefined_citation";
        }
        if reference_undef_re().is_match(message) {
            return "undefined_reference";
        }
        return "tex_warning";
    }
    if missing_file_re().is_match(message) {
        return "missing_package";
    }
    "tex_error"
}

pub fn parse_tex_diagnostics(
    text: &str,
    source_root: Option<&str>,
    base_dir: Option<&str>,
    max_diagnostics: usize,
) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String, Option<i64>, String)> = HashSet::new();
    let mut current_file = String::new();
    let mut lines_iter = text.lines();
    let mut pending: VecDeque<&str> = VecDeque::with_capacity(8);

    loop {
        while pending.len() < 8 {
            match lines_iter.next() {
                Some(l) => pending.push_back(l),
                None => break,
            }
        }
        let Some(raw) = pending.pop_front() else {
            break;
        };
        let line = raw.trim();
        let row: (String, String, String, String, Option<i64>) =
            if let Some(caps) = file_line_re().captures(line) {
                let message: String = caps["message"].trim().chars().take(2000).collect();
                current_file = diagnostic_file(&caps["file"], source_root, base_dir);
                let severity = if message.contains("Warning") {
                    "warning"
                } else {
                    "error"
                };
                let code = diagnostic_code(severity, &message);
                let ln: i64 = caps["line"].parse().unwrap_or(0);
                (
                    severity.to_string(),
                    code.to_string(),
                    message,
                    current_file.clone(),
                    Some(ln),
                )
            } else if line.starts_with('!')
                || line.contains("LaTeX Error:")
                || line.contains("Undefined control sequence")
            {
                let message: String = line.chars().take(2000).collect();
                let line_no = pending.iter().find_map(|follow| {
                    log_line_re()
                        .captures(follow.trim())
                        .and_then(|c| c[1].parse::<i64>().ok())
                });
                let code = diagnostic_code("error", &message);
                (
                    "error".to_string(),
                    code.to_string(),
                    message,
                    current_file.clone(),
                    line_no,
                )
            } else if line.contains("Warning:") || line.contains("undefined references") {
                let message: String = line.chars().take(2000).collect();
                let line_no = on_input_line_re()
                    .captures(line)
                    .and_then(|c| c[1].parse::<i64>().ok());
                let code = diagnostic_code("warning", &message);
                (
                    "warning".to_string(),
                    code.to_string(),
                    message,
                    current_file.clone(),
                    line_no,
                )
            } else {
                continue;
            };

        let msg_prefix: String = row.2.chars().take(200).collect();
        let key = (row.0.clone(), row.3.clone(), row.4, msg_prefix);
        if seen.contains(&key) {
            continue;
        }
        let val = json!({
            "severity": row.0,
            "code": row.1,
            "message": row.2,
            "file": row.3,
            "line": row.4,
        });
        if rows.len() < max_diagnostics {
            rows.push(val);
            seen.insert(key);
        } else if row.0 == "error" {
            if let Some(pos) = rows
                .iter()
                .position(|old| old.get("severity").and_then(Value::as_str) == Some("warning"))
            {
                let old = &rows[pos];
                let old_key = (
                    old.get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    old.get("file")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    old.get("line").and_then(Value::as_i64),
                    old.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>(),
                );
                seen.remove(&old_key);
                rows[pos] = val;
                seen.insert(key);
            }
        }
    }
    rows
}

pub fn overfull_diagnostics(
    text: &str,
    source_root: Option<&str>,
    base_dir: Option<&str>,
) -> Vec<Value> {
    overfull_boxes(text)
        .into_iter()
        .map(|box_val| {
            let raw_file = box_val.get("file").and_then(Value::as_str).unwrap_or("");
            let file = if raw_file.is_empty() {
                String::new()
            } else {
                diagnostic_file(raw_file, source_root, base_dir)
            };
            let box_kind = box_val.get("box").and_then(Value::as_str).unwrap_or("hbox");
            let record: String = box_val
                .get("record")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(2000)
                .collect();
            let line = box_val
                .get("lines")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_i64);
            json!({
                "severity": "warning",
                "code": format!("overfull_{box_kind}"),
                "message": record,
                "file": file,
                "line": line,
            })
        })
        .collect()
}

// ── Academic source & PDF quality checks (packages/tofu-paper/src) ────────────

const MAX_ROWS: usize = 64;
const MAX_ROWS_PER_RULE: usize = 16;
const DPI_WARNING: i64 = 200;
const DPI_ERROR: i64 = 120;

fn strip_tex_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(ch) = chars.next() {
        if ch == '%' && prev != Some('\\') {
            for c in chars.by_ref() {
                if c == '\n' {
                    out.push('\n');
                    prev = Some('\n');
                    break;
                }
            }
            continue;
        }
        out.push(ch);
        prev = Some(ch);
    }
    out
}

fn line_at(text: &str, byte_pos: usize) -> i64 {
    let end = byte_pos.min(text.len());
    text[..end].bytes().filter(|&b| b == b'\n').count() as i64 + 1
}

fn check_row(severity: &str, code: &str, message: &str, file: &str, line: Option<i64>) -> Value {
    json!({
        "severity": severity,
        "code": code,
        "message": message.chars().take(2000).collect::<String>(),
        "file": file.chars().take(512).collect::<String>(),
        "line": line,
    })
}

pub fn balanced_braces(text: &str, open_byte_pos: usize) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut depth: i32 = 0;
    let mut pos = open_byte_pos;
    while pos < bytes.len() {
        let b = bytes[pos];
        let escaped = pos > 0 && bytes[pos - 1] == b'\\';
        if b == b'{' && !escaped {
            depth += 1;
        } else if b == b'}' && !escaped {
            depth -= 1;
            if depth == 0 {
                return (text[open_byte_pos + 1..pos].to_string(), pos + 1);
            }
        }
        pos += 1;
    }
    let start = (open_byte_pos + 1).min(text.len());
    (text[start..].to_string(), text.len())
}

fn float_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\{(figure\*?|table\*?)\}").expect("static regex"))
}

struct FloatBlock<'a> {
    env: &'a str,
    full_start: usize,
    full_end: usize,
    body_start: usize,
    body: &'a str,
}

fn find_float_blocks(text: &str) -> Vec<FloatBlock<'_>> {
    let mut blocks = Vec::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(caps) = float_begin_re().captures(&text[cursor..]) else {
            break;
        };
        let full_m = caps.get_match();
        let Some(env_m) = caps.get(1) else {
            cursor += full_m.end();
            continue;
        };
        let full_start = cursor + full_m.start();
        let body_start = cursor + full_m.end();
        let env = &text[cursor + env_m.start()..cursor + env_m.end()];
        let end_pat = format!("\\end{{{env}}}");
        if let Some(rel_end) = text[body_start..].find(&end_pat) {
            let body_end = body_start + rel_end;
            let full_end = body_end + end_pat.len();
            blocks.push(FloatBlock {
                env,
                full_start,
                full_end,
                body_start,
                body: &text[body_start..body_end],
            });
            cursor = full_end;
        } else {
            cursor = body_start;
        }
    }
    blocks
}

fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^{}\s]+)\}").expect("static regex"))
}

fn ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:ref|eqref|pageref|autoref|cref|Cref|vref|namecref)\s*\{([^{}]+)\}")
            .expect("static regex")
    })
}

fn caption_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\caption\s*(?:\[[^\]]{0,400}\])?\s*\{").expect("static regex"))
}

fn hardcoded_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:Figure|Table|Section|Chapter|Appendix)\s*~\s*\d+|Fig\.?\s*~?\s*\d+")
            .expect("static regex")
    })
}

fn word_adj_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:cite|citep|citet|citealt|citealp|citeauthor|citeyear|citeyearpar|parencite|textcite|autocite|footcite|ref|eqref|autoref|cref|Cref|vref)\s*(?:\[[^\]]{0,200}\])?\s*\{")
            .expect("static regex")
    })
}

fn checks_section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(section|subsection|subsubsection)\s*\*?\s*\{").expect("static regex")
    })
}

fn checks_subsection_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\subsection\s*\*?\s*\{").expect("static regex"))
}

fn checks_input_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:input|include|subfile)\s*\{").expect("static regex"))
}

fn todo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"TODO|FIXME|XXX|\\todo\s*(?:\[[^\]]{0,200}\])?\s*\{").expect("static regex")
    })
}

fn includegraphics_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\includegraphics\s*(?:\[[^\]]{0,400}\])?\s*\{([^{}]{1,512})\}")
            .expect("static regex")
    })
}

fn graphicspath_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\graphicspath\s*\{((?:\s*\{[^{}]{0,256}\})+)\}").expect("static regex")
    })
}

fn graphicspath_dir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([^{}]{0,256})\}").expect("static regex"))
}

// Length-spec regexes
fn length_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\s*[+-]?\s*(?P<factor>\d+(?:[.,]\d*)?|[.,]\d+)?\s*(?:(?:true\s*)?(?P<unit>pt|pc|in|bp|cm|mm|dd|cc|sp|em|ex|px|nd|nc)|(?P<register>\\[A-Za-z@]+))\s*$",
        )
        .expect("static regex")
    })
}

fn length_vocab_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[\s\d.,+\-]*(?:[A-Za-z]+|\\[A-Za-z@]+)?\s*$").expect("static regex")
    })
}

fn tabular_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\begin\s*\{(tabular\*|tabularx|tabulary|tabular|longtable\*?|array)\}")
            .expect("static regex")
    })
}

fn minipage_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\s*\{minipage\}|\\parbox").expect("static regex"))
}

fn includegraphics_opts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\includegraphics\s*\*?\s*\[([^\]]{0,400})\]").expect("static regex")
    })
}

fn scaling_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:resizebox|scalebox|rotatebox|adjustbox)\b|\\begin\s*\{(?:adjustbox|sideways\w*|landscape)\}",
        )
        .expect("static regex")
    })
}

const LINE_WIDTH_REGISTERS: &[&str] = &["\\textwidth", "\\linewidth", "\\columnwidth", "\\hsize"];

fn skip_optional(text: &str, mut pos: usize) -> usize {
    let bytes = text.as_bytes();
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || bytes[pos] != b'[' {
            return pos;
        }
        match text[pos..].find(']') {
            Some(rel) => pos = pos + rel + 1,
            None => return bytes.len(),
        }
    }
}

fn brace_argument(text: &str, pos: usize) -> Option<(String, usize, usize)> {
    let p = skip_optional(text, pos);
    if p >= text.len() || text.as_bytes()[p] != b'{' {
        return None;
    }
    let (content, end) = balanced_braces(text, p);
    Some((content, p + 1, end))
}

fn column_widths(spec: &str, offset: usize) -> Vec<(String, String, usize)> {
    let mut found = Vec::new();
    let bytes = spec.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let ch = bytes[pos] as char;
        if matches!(ch, '>' | '<' | '@' | '!') {
            if let Some((_, _, end)) = brace_argument(spec, pos + 1) {
                pos = end;
            } else {
                pos += 1;
            }
            continue;
        }
        if matches!(ch, 'p' | 'm' | 'b') {
            if let Some((arg, _, end)) = brace_argument(spec, pos + 1) {
                found.push((format!("{ch}{{{arg}}}"), arg, offset + pos));
                pos = end;
                continue;
            }
        }
        pos += 1;
    }
    found
}

fn width_sites(text: &str) -> Vec<(String, String, usize)> {
    let mut sites = Vec::new();
    for caps in tabular_begin_re().captures_iter(text) {
        let full = caps.get_match();
        let env = &caps[1];
        let mut pos = full.end();
        if matches!(env, "tabular*" | "tabularx" | "tabulary") {
            let Some((w, _, w_end)) = brace_argument(text, pos) else {
                continue;
            };
            sites.push((format!("{}{{{w}}}", full.as_str()), w, full.start()));
            pos = w_end;
        }
        if let Some((spec, spec_start, _)) = brace_argument(text, pos) {
            sites.extend(column_widths(&spec, spec_start));
        }
    }
    for m in minipage_begin_re().find_iter(text) {
        if m.as_str() == "\\parbox" {
            if let Some(next_ch) = text[m.end()..].chars().next() {
                if next_ch.is_ascii_alphabetic() {
                    continue;
                }
            }
        }
        if let Some((w, _, _)) = brace_argument(text, m.end()) {
            sites.push((format!("{}{{{w}}}", m.as_str()), w, m.start()));
        }
    }
    for caps in includegraphics_opts_re().captures_iter(text) {
        let full = caps.get_match();
        for option in caps[1].split(',') {
            if let Some((key, value)) = option.split_once('=') {
                if key.trim() == "width" && !value.is_empty() {
                    sites.push((
                        format!("width={}", value.trim()),
                        value.to_string(),
                        full.start(),
                    ));
                }
            }
        }
    }
    sites
}

fn format_py_g(val: f64) -> String {
    if val == 0.0 {
        return "0".to_string();
    }
    let abs = val.abs();
    if !(1e-4..1e6).contains(&abs) {
        let s = format!("{val:.5e}");
        if let Some((mant, exp)) = s.split_once('e') {
            let m = mant.trim_end_matches('0').trim_end_matches('.');
            let exp_i: i32 = exp.parse().unwrap_or(0);
            let sign = if exp_i >= 0 { "+" } else { "-" };
            return format!("{m}e{sign}{:02}", exp_i.abs());
        }
        return s;
    }
    // 6 significant digits without trailing zeros
    let digits = if abs >= 1.0 {
        let int_digits = abs.log10().floor() as usize + 1;
        6usize.saturating_sub(int_digits)
    } else {
        let lead_zeros = (-abs.log10().floor()) as usize - 1;
        6 + lead_zeros
    };
    let s = format!("{val:.digits$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

struct TexSourceDoc {
    path: String,
    raw: String,
    text: String,
}

fn section_spans(text: &str) -> Vec<(i64, usize, &str)> {
    let sections: Vec<regex::Captures> = checks_section_re()
        .captures_iter(text)
        .filter(|c| &c[1] == "section")
        .collect();
    let mut spans = Vec::new();
    for (idx, caps) in sections.iter().enumerate() {
        let full = caps.get_match();
        let end = sections
            .get(idx + 1)
            .map(|nxt| nxt.get_match().start())
            .unwrap_or(text.len());
        spans.push((
            line_at(text, full.start()),
            full.end(),
            &text[full.end()..end],
        ));
    }
    spans
}

fn severity_rank(sev: &str) -> usize {
    match sev {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    }
}

/// Run all pure TeX source checks on pre-read `{path, raw}` files.
/// Also returns extracted `\graphicspath` directories and `\includegraphics` target sites
/// so Python only performs thin filesystem existence checks for `includegraphics_missing_file`.
pub fn run_pure_source_checks(tex_files: &[(String, String)], extra_rows: &[Value]) -> Value {
    let sources: Vec<TexSourceDoc> = tex_files
        .iter()
        .map(|(path, raw)| TexSourceDoc {
            path: path.clone(),
            raw: raw.clone(),
            text: strip_tex_comments(raw),
        })
        .collect();

    let mut referenced_keys: HashSet<String> = HashSet::new();
    let mut graphicspath_dirs: Vec<String> = Vec::new();
    let mut includegraphics_sites: Vec<Value> = Vec::new();

    for src in &sources {
        for caps in ref_re().captures_iter(&src.text) {
            for k in caps[1].split(',') {
                let t = k.trim();
                if !t.is_empty() {
                    referenced_keys.insert(t.to_string());
                }
            }
        }
        for caps in graphicspath_re().captures_iter(&src.text) {
            for dc in graphicspath_dir_re().captures_iter(&caps[1]) {
                graphicspath_dirs.push(dc[1].trim().to_string());
            }
        }
        for caps in includegraphics_re().captures_iter(&src.text) {
            let target = caps[1].trim();
            if !target.is_empty() && !target.contains('\\') && !target.contains("://") {
                let line = line_at(&src.text, caps.get_match().start());
                includegraphics_sites.push(json!({
                    "file": src.path,
                    "line": line,
                    "target": target,
                }));
            }
        }
    }

    let mut all_rows: Vec<Value> = Vec::new();

    // 1. length_specs
    {
        let mut rows = Vec::new();
        for src in &sources {
            let float_blocks = find_float_blocks(&src.text);
            for (shown, width, pos) in width_sites(&src.text) {
                let line = line_at(&src.text, pos);
                let parsed = length_re().captures(&width);
                let caps = match parsed {
                    Some(c) if !(c.name("unit").is_some() && c.name("factor").is_none()) => c,
                    other => {
                        if other.is_none() && !length_vocab_re().is_match(&width) {
                            continue;
                        }
                        rows.push(check_row(
                            "error",
                            "length_malformed",
                            &format!(
                                "{shown} is not a TeX dimension (a number followed by a unit such as pt/cm/em or a length register such as \\linewidth); TeX either stops or inserts pt, and a corrupted width usually means a formatter rewrote the number"
                            ),
                            &src.path,
                            Some(line),
                        ));
                        continue;
                    }
                };
                let factor_str = caps
                    .name("factor")
                    .map(|m| m.as_str().replace(',', "."))
                    .unwrap_or_else(|| "1".to_string());
                let factor: f64 = factor_str.parse().unwrap_or(1.0);
                let reg = caps.name("register").map(|m| m.as_str()).unwrap_or("");
                if !LINE_WIDTH_REGISTERS.contains(&reg) || factor <= 1.0 {
                    continue;
                }
                let scaled = float_blocks.iter().any(|b| {
                    b.full_start <= pos
                        && pos < b.full_end
                        && scaling_re().is_match(&src.text[b.full_start..b.full_end])
                });
                let fg = format_py_g(factor);
                if scaled {
                    rows.push(check_row(
                        "info",
                        "length_exceeds_line",
                        &format!(
                            "{shown} is {fg} times the line width inside a scaled or rotated float; the compile log's Overfull records decide whether it fits"
                        ),
                        &src.path,
                        Some(line),
                    ));
                } else {
                    rows.push(check_row(
                        "warning",
                        "length_exceeds_line",
                        &format!(
                            "{shown} is {fg} times the line width: a single box wider than its line overflows it. Usually a corrupted spec (e.g. 0.05 rewritten as 5); if the table is scaled or rotated elsewhere this is a false positive, and the compile log's Overfull records are authoritative"
                        ),
                        &src.path,
                        Some(line),
                    ));
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 2. duplicate_label
    {
        let mut seen: HashMap<String, (String, i64)> = HashMap::new();
        let mut rows = Vec::new();
        for src in &sources {
            for caps in label_re().captures_iter(&src.text) {
                let key = caps[1].to_string();
                let line = line_at(&src.text, caps.get_match().start());
                if let Some((first_file, first_line)) = seen.get(&key) {
                    rows.push(check_row(
                        "error",
                        "duplicate_label",
                        &format!(
                            "\\label{{{key}}} is defined more than once (first at {first_file}:{first_line}); cross-references become ambiguous"
                        ),
                        &src.path,
                        Some(line),
                    ));
                } else {
                    seen.insert(key, (src.path.clone(), line));
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 3 & 4: extra_rows (includegraphics_missing_file + undefined_crossrefs passed from caller if any)
    all_rows.extend(extra_rows.iter().cloned());

    // 5. figure_without_label
    {
        let mut rows = Vec::new();
        for src in &sources {
            for b in find_float_blocks(&src.text) {
                if b.env.starts_with("figure") && !b.body.contains("\\label") {
                    rows.push(check_row(
                        "warning",
                        "figure_without_label",
                        "figure environment has no \\label; it cannot be referenced and is invisible to readers",
                        &src.path,
                        Some(line_at(&src.text, b.full_start)),
                    ));
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 6. figure_not_referenced
    {
        let mut rows = Vec::new();
        for src in &sources {
            for b in find_float_blocks(&src.text) {
                for caps in label_re().captures_iter(b.body) {
                    let key = &caps[1];
                    if !referenced_keys.contains(key) {
                        let abs_pos = b.body_start + caps.get_match().start();
                        rows.push(check_row(
                            "warning",
                            "figure_not_referenced",
                            &format!(
                                "\\label{{{key}}} inside a {} is never referenced by any \\ref/\\autoref/\\cref",
                                b.env
                            ),
                            &src.path,
                            Some(line_at(&src.text, abs_pos)),
                        ));
                    }
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 7. hardcoded_ref_number
    {
        let mut rows = Vec::new();
        for src in &sources {
            for m in hardcoded_ref_re().find_iter(&src.text) {
                let prev_bad = src.text[..m.start()]
                    .chars()
                    .next_back()
                    .map(|c| c == '\\' || c.is_ascii_alphabetic())
                    .unwrap_or(false);
                if prev_bad {
                    continue;
                }
                rows.push(check_row(
                    "warning",
                    "hardcoded_ref_number",
                    &format!(
                        "Hard-coded cross-reference '{}'; use \\ref so numbering tracks the output",
                        m.as_str()
                    ),
                    &src.path,
                    Some(line_at(&src.text, m.start())),
                ));
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 8. caption_missing_period
    {
        let mut rows = Vec::new();
        for src in &sources {
            for m in caption_re().find_iter(&src.text) {
                let (content, _) = balanced_braces(&src.text, m.end() - 1);
                let mut tail = content.trim_end().trim_end_matches('~').trim_end();
                while let Some(stripped) = tail.strip_suffix("\\relax") {
                    tail = stripped.trim_end();
                }
                if let Some(last_ch) = tail.chars().next_back() {
                    if !matches!(last_ch, '.' | '?' | '!' | '}') {
                        let tail_chars: Vec<char> = tail.chars().collect();
                        let start = tail_chars.len().saturating_sub(60);
                        let snippet: String = tail_chars[start..].iter().collect();
                        rows.push(check_row(
                            "warning",
                            "caption_missing_period",
                            &format!(
                                "Caption does not end with terminal punctuation: \"{snippet}\""
                            ),
                            &src.path,
                            Some(line_at(&src.text, m.start())),
                        ));
                    }
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 9. heading_level_skip
    {
        let mut rows = Vec::new();
        for src in &sources {
            for (_, body_start, body) in section_spans(&src.text) {
                if let Some(first) = checks_section_re().captures(body) {
                    if &first[1] == "subsubsection" {
                        let abs_pos = body_start + first.get_match().start();
                        rows.push(check_row(
                            "warning",
                            "heading_level_skip",
                            "\\subsubsection directly under \\section with no \\subsection between; heading levels must not skip",
                            &src.path,
                            Some(line_at(&src.text, abs_pos)),
                        ));
                    }
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 10. missing_nbsp_before_cite
    {
        let mut rows = Vec::new();
        for src in &sources {
            for m in word_adj_cmd_re().find_iter(&src.text) {
                let prev_ok = src.text[..m.start()]
                    .chars()
                    .next_back()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
                if !prev_ok {
                    continue;
                }
                let head = m.as_str().split('{').next().unwrap_or(m.as_str());
                rows.push(check_row(
                    "info",
                    "missing_nbsp_before_cite",
                    &format!(
                        "Word directly abuts '{head}'; insert a tie: 'word~\\cite{{...}}' so a line break cannot separate them"
                    ),
                    &src.path,
                    Some(line_at(&src.text, m.start())),
                ));
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 11. single_subsection
    {
        let mut rows = Vec::new();
        for src in &sources {
            for (sec_line, _, body) in section_spans(&src.text) {
                if checks_input_re().is_match(body) {
                    continue;
                }
                if checks_subsection_re().find_iter(body).count() == 1 {
                    rows.push(check_row(
                        "info",
                        "single_subsection",
                        "Section contains exactly one \\subsection; either add a sibling or promote the material into the section",
                        &src.path,
                        Some(sec_line),
                    ));
                }
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    // 12. todo_markers (raw text)
    {
        let mut rows = Vec::new();
        for src in &sources {
            for m in todo_re().find_iter(&src.raw) {
                if !m.as_str().starts_with('\\') {
                    let prev_alpha = src.raw[..m.start()]
                        .chars()
                        .next_back()
                        .map(|c| c.is_ascii_alphabetic())
                        .unwrap_or(false);
                    let next_alpha = src.raw[m.end()..]
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_alphabetic())
                        .unwrap_or(false);
                    if prev_alpha || next_alpha {
                        continue;
                    }
                }
                let shown: String = m.as_str().chars().take(40).collect();
                rows.push(check_row(
                    "info",
                    "todo_markers",
                    &format!("Leftover marker '{shown}'; resolve or remove before submission"),
                    &src.path,
                    Some(line_at(&src.raw, m.start())),
                ));
            }
        }
        all_rows.extend(rows.into_iter().take(MAX_ROWS_PER_RULE));
    }

    all_rows.sort_by(|a, b| {
        let sa = severity_rank(a.get("severity").and_then(Value::as_str).unwrap_or(""));
        let sb = severity_rank(b.get("severity").and_then(Value::as_str).unwrap_or(""));
        let fa = a.get("file").and_then(Value::as_str).unwrap_or("");
        let fb = b.get("file").and_then(Value::as_str).unwrap_or("");
        let la = a.get("line").and_then(Value::as_i64).unwrap_or(0);
        let lb = b.get("line").and_then(Value::as_i64).unwrap_or(0);
        sa.cmp(&sb)
            .then_with(|| fa.cmp(fb))
            .then_with(|| la.cmp(&lb))
    });
    all_rows.truncate(MAX_ROWS);

    json!({
        "rows": all_rows,
        "graphicspath_dirs": graphicspath_dirs,
        "includegraphics_sites": includegraphics_sites,
    })
}

pub fn parse_pdffonts(output: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    for line in output.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let len = tokens.len();
        let (embedded, name_end) = if len >= 5
            && tokens[len - 5..len - 2]
                .iter()
                .all(|&t| t == "yes" || t == "no")
            && tokens[len - 2].chars().all(|c| c.is_ascii_digit())
            && !tokens[len - 2].is_empty()
            && tokens[len - 1].chars().all(|c| c.is_ascii_digit())
            && !tokens[len - 1].is_empty()
        {
            (tokens[len - 5], len - 5)
        } else if len >= 3 && tokens[len - 3..].iter().all(|&t| t == "yes" || t == "no") {
            (tokens[len - 3], len - 3)
        } else {
            continue;
        };
        if embedded == "no" {
            let head = if name_end > 0 {
                &tokens[..name_end]
            } else {
                &["?"]
            };
            let name: String = head[0].chars().take(120).collect();
            let ftype_joined = head[1..].join(" ");
            let ftype: String = if ftype_joined.is_empty() {
                "?".to_string()
            } else {
                ftype_joined.chars().take(80).collect()
            };
            rows.push(json!({"name": name, "type": ftype}));
        }
    }
    rows
}

pub fn parse_pdfimages(output: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    for line in output.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 14 {
            continue;
        }
        let Ok(page) = tokens[0].parse::<i64>() else {
            continue;
        };
        let Ok(x_ppi) = tokens[tokens.len() - 4].parse::<i64>() else {
            continue;
        };
        let Ok(y_ppi) = tokens[tokens.len() - 3].parse::<i64>() else {
            continue;
        };
        if tokens[2] != "image" {
            continue;
        }
        rows.push(json!({
            "page": page,
            "x_ppi": x_ppi,
            "y_ppi": y_ppi,
            "width": tokens[3],
            "height": tokens[4],
        }));
    }
    rows
}

pub fn fonts_rows(output: Option<&str>) -> Vec<Value> {
    let Some(out) = output else {
        return vec![check_row(
            "info",
            "fonts_check_failed",
            "pdffonts probe timed out or failed; font embedding not verified",
            "",
            None,
        )];
    };
    let missing = parse_pdffonts(out);
    if missing.is_empty() {
        return vec![check_row(
            "info",
            "fonts_embedded",
            "All fonts are embedded (pdffonts emb=yes)",
            "",
            None,
        )];
    }
    let mut rows: Vec<Value> = missing
        .iter()
        .take(8)
        .map(|font| {
            let name = font.get("name").and_then(Value::as_str).unwrap_or("?");
            let ftype = font.get("type").and_then(Value::as_str).unwrap_or("?");
            check_row(
                "error",
                "fonts_embedded",
                &format!("Font '{name}' ({ftype}) is NOT embedded — a hard IEEE/ACM submission requirement"),
                "",
                None,
            )
        })
        .collect();
    if missing.len() > 8 {
        rows.push(check_row(
            "error",
            "fonts_embedded",
            &format!("…and {} more non-embedded fonts", missing.len() - 8),
            "",
            None,
        ));
    }
    rows
}

pub fn image_dpi_rows(output: Option<&str>) -> Vec<Value> {
    let Some(out) = output else {
        return vec![check_row(
            "info",
            "image_dpi_check_failed",
            "pdfimages probe timed out or failed; image DPI not verified",
            "",
            None,
        )];
    };
    let mut rows = Vec::new();
    for image in parse_pdfimages(out) {
        let x = image.get("x_ppi").and_then(Value::as_i64).unwrap_or(0);
        let y = image.get("y_ppi").and_then(Value::as_i64).unwrap_or(0);
        let dpi = x.min(y);
        if dpi >= DPI_WARNING {
            continue;
        }
        let severity = if dpi < DPI_ERROR { "error" } else { "warning" };
        let thresh = if severity == "error" {
            DPI_ERROR
        } else {
            DPI_WARNING
        };
        let page = image.get("page").and_then(Value::as_i64).unwrap_or(0);
        let width = image.get("width").and_then(Value::as_str).unwrap_or("");
        let height = image.get("height").and_then(Value::as_str).unwrap_or("");
        rows.push(check_row(
            severity,
            "image_dpi",
            &format!(
                "Raster image on page {page} ({width}x{height} px) has effective {dpi} DPI (<{thresh}); regenerate at higher resolution"
            ),
            "",
            None,
        ));
        if rows.len() >= 16 {
            break;
        }
    }
    rows
}

pub fn format_quality_report(source_rows: &[Value], pdf_rows: &[Value]) -> String {
    let mut err_n = 0usize;
    let mut warn_n = 0usize;
    let mut info_n = 0usize;
    for row in source_rows.iter().chain(pdf_rows.iter()) {
        match row.get("severity").and_then(Value::as_str) {
            Some("error") => err_n += 1,
            Some("warning") => warn_n += 1,
            Some("info") => info_n += 1,
            _ => {}
        }
    }
    let headline = if err_n > 0 {
        "✗ 投稿就绪检查未通过"
    } else if warn_n > 0 {
        "△ 投稿就绪检查有警告"
    } else {
        "✓ 投稿就绪检查通过"
    };
    let mut lines = vec![format!(
        "{headline}：错误 {err_n} · 警告 {warn_n} · 提示 {info_n}"
    )];

    let mut emit = |title: &str, rows: &[Value]| {
        if rows.is_empty() {
            lines.push(format!("{title}：无问题。"));
            return;
        }
        lines.push(format!("{title}："));
        let mut shown: Vec<&Value> = rows
            .iter()
            .filter(|r| r.get("severity").and_then(Value::as_str) != Some("info"))
            .collect();
        let infos: Vec<&Value> = rows
            .iter()
            .filter(|r| r.get("severity").and_then(Value::as_str) == Some("info"))
            .take(24)
            .collect();
        shown.extend(infos);
        for row in &shown {
            let sev = row.get("severity").and_then(Value::as_str).unwrap_or("");
            let file = row.get("file").and_then(Value::as_str).unwrap_or("");
            let mut where_s = if file.is_empty() {
                "-".to_string()
            } else {
                file.to_string()
            };
            if let Some(ln) = row.get("line").and_then(Value::as_i64) {
                if ln != 0 {
                    where_s.push_str(&format!(":{ln}"));
                }
            }
            let msg: String = row
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            let code = row.get("code").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  [{sev}] {where_s} {msg}（{code}）"));
        }
        if rows.len() > shown.len() {
            lines.push(format!("  …另有 {} 条提示未列出", rows.len() - shown.len()));
        }
    };

    emit("源码检查", source_rows);
    emit("PDF 检查（最近一次已保留构建）", pdf_rows);
    lines.push("先修 error，再处理 warning；改完用 paper_build 复验。".to_string());
    lines.join("\n")
}

// ── LaTeX layout & SyncTeX (packages/tofu-paper/src + builds/synctex + builds/layout) ──

const FONT_FALLBACKS: &[(&str, &str)] = &[
    ("Times New Roman", "TeX Gyre Termes"),
    ("Arial", "TeX Gyre Heros"),
    ("Helvetica", "TeX Gyre Heros"),
    ("Courier New", "TeX Gyre Cursor"),
    ("SimSun", "FandolSong"),
    ("NSimSun", "FandolSong"),
    ("SimHei", "FandolHei"),
    ("SimKai", "FandolKai"),
    ("KaiTi", "FandolKai"),
    ("SimFang", "FandolFang"),
    ("FangSong", "FandolFang"),
    ("Microsoft YaHei", "FandolHei"),
];

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn fonts_conf_text(
    workdir: &str,
    cachedir: &str,
    base_conf: Option<&str>,
    extra_dirs: &[String],
) -> String {
    let base = base_conf
        .filter(|s| !s.is_empty())
        .unwrap_or("/etc/fonts/fonts.conf");
    let mut parts = vec![
        "<?xml version=\"1.0\"?>".to_string(),
        "<!DOCTYPE fontconfig SYSTEM \"fonts.dtd\">".to_string(),
        "<fontconfig>".to_string(),
        format!(
            "  <include ignore_missing=\"yes\">{}</include>",
            xml_escape(base)
        ),
        format!("  <dir>{}</dir>", xml_escape(workdir)),
    ];
    for dir in extra_dirs {
        parts.push(format!("  <dir>{}</dir>", xml_escape(dir)));
    }
    for &(want, fallback) in FONT_FALLBACKS {
        parts.push(format!(
            "  <match target=\"pattern\"><test qual=\"any\" name=\"family\"><string>{}</string></test><edit name=\"family\" mode=\"append\"><string>{}</string></edit></match>",
            xml_escape(want),
            xml_escape(fallback)
        ));
    }
    parts.push(format!("  <cachedir>{}</cachedir>", xml_escape(cachedir)));
    parts.push("</fontconfig>".to_string());
    format!("{}\n", parts.join("\n"))
}

pub fn extract_latex_errors(log_text: &str, limit: usize) -> Vec<String> {
    let lines: Vec<&str> = log_text.split('\n').collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("! ") {
            let end = (i + 3).min(lines.len());
            out.push(lines[i..end].join("\n"));
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

const TEX_PT_TO_BP: f64 = 72.0 / 72.27;
const ONE_INCH_PT: f64 = 72.27;
const SP_TO_BP: f64 = (72.0 / 72.27) / 65536.0;
const BODY_BOTTOM_EPS_BP: f64 = 3.0;

fn pages_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)Output written on\s+\S+\s+\((\d+)\s+pages?").expect("static regex")
    })
}

fn geometry_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^\*\s*\\([A-Za-z]+)\s*=\s*(-?[\d.]+)pt").expect("static regex")
    })
}

fn synctex_input_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Input:(\d+):(.+)$").expect("static regex"))
}

fn synctex_box_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[\(\[hv](\d+),(\d+):(-?\d+),(-?\d+):(-?\d+),(-?\d+),(-?\d+)")
            .expect("static regex")
    })
}

pub fn pages_from_log_text(log_text: Option<&str>) -> Option<i64> {
    let t = log_text?;
    pages_re()
        .captures(t)
        .and_then(|c| c[1].parse::<i64>().ok())
}

pub fn parse_geometry_fields(log_text: Option<&str>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(t) = log_text else {
        return out;
    };
    for caps in geometry_field_re().captures_iter(t) {
        if let Ok(v) = caps[2].parse::<f64>() {
            out.insert(caps[1].to_string(), json!(v));
        }
    }
    out
}

pub fn text_block_bottom_bp(fields: &Map<String, Value>) -> Option<f64> {
    let textheight = fields.get("textheight")?.as_f64()?;
    let topmargin = fields.get("topmargin")?.as_f64()?;
    let headheight = fields.get("headheight")?.as_f64()?;
    let headsep = fields.get("headsep")?.as_f64()?;
    let voffset = fields.get("voffset").and_then(Value::as_f64).unwrap_or(0.0);
    let top_pt = ONE_INCH_PT + voffset + topmargin + headheight + headsep;
    Some((top_pt + textheight) * TEX_PT_TO_BP)
}

pub fn text_block_top_bp(fields: &Map<String, Value>) -> Option<f64> {
    let topmargin = fields.get("topmargin")?.as_f64()?;
    let headheight = fields.get("headheight")?.as_f64()?;
    let headsep = fields.get("headsep")?.as_f64()?;
    let voffset = fields.get("voffset").and_then(Value::as_f64).unwrap_or(0.0);
    let top_pt = ONE_INCH_PT + voffset + topmargin + headheight + headsep;
    Some(top_pt * TEX_PT_TO_BP)
}

#[derive(Debug, Clone)]
pub struct SyncTexBox {
    pub page: i64,
    pub v: f64,
    pub h: f64,
    pub width: f64,
    pub height: f64,
}

impl SyncTexBox {
    pub fn to_value(&self) -> Value {
        json!({
            "page": self.page,
            "v": self.v,
            "h": self.h,
            "width": self.width,
            "height": self.height,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ParsedSyncTex {
    pub inputs: HashMap<i64, String>,
    pub by_line: HashMap<(i64, i64), SyncTexBox>,
    pub hbox_last_by_line: HashMap<(i64, i64), SyncTexBox>,
    pub lines_by_tag: HashMap<i64, Vec<i64>>,
    pub page_bottoms: HashMap<i64, f64>,
    pub page_box_vs: HashMap<i64, Vec<f64>>,
    pub max_page: i64,
}

pub fn parse_synctex_struct(raw: &str) -> ParsedSyncTex {
    let mut inputs: HashMap<i64, String> = HashMap::new();
    let mut by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut hbox_last_by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut lines_by_tag: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut page_bottoms: HashMap<i64, f64> = HashMap::new();
    let mut page_box_vs: HashMap<i64, Vec<f64>> = HashMap::new();
    let mut page: Option<i64> = None;
    let mut max_page: i64 = 0;

    for line in raw.split('\n') {
        let Some(first) = line.as_bytes().first().copied() else {
            continue;
        };
        match first {
            b'I' => {
                if let Some(caps) = synctex_input_re().captures(line) {
                    if let Ok(tag) = caps[1].parse::<i64>() {
                        inputs.insert(tag, caps[2].trim().to_string());
                    }
                }
                continue;
            }
            b'{' => {
                let num = line[1..].trim();
                if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(p) = num.parse::<i64>() {
                        page = Some(p);
                        if p > max_page {
                            max_page = p;
                        }
                    }
                }
                continue;
            }
            b'}' => {
                page = None;
                continue;
            }
            _ => {}
        }
        let Some(cur_page) = page else {
            continue;
        };
        let Some(caps) = synctex_box_re().captures(line) else {
            continue;
        };
        let tag: i64 = caps[1].parse().unwrap_or(0);
        let ln: i64 = caps[2].parse().unwrap_or(0);
        let h_sp: i64 = caps[3].parse().unwrap_or(0);
        let v_sp: i64 = caps[4].parse().unwrap_or(0);
        let w_sp: i64 = caps[5].parse().unwrap_or(0);
        let ht_sp: i64 = caps[6].parse().unwrap_or(0);
        let d_sp: i64 = caps[7].parse().unwrap_or(0);
        let v_bp = ((v_sp + d_sp) as f64) * SP_TO_BP;
        let rec = SyncTexBox {
            page: cur_page,
            v: v_bp,
            h: (h_sp as f64) * SP_TO_BP,
            width: (w_sp as f64) * SP_TO_BP,
            height: ((ht_sp + d_sp) as f64) * SP_TO_BP,
        };
        let key = (tag, ln);
        if let std::collections::hash_map::Entry::Vacant(e) = by_line.entry(key) {
            e.insert(rec.clone());
            lines_by_tag.entry(tag).or_default().push(ln);
        }
        if first == b'(' || first == b'h' {
            hbox_last_by_line.insert(key, rec);
        }
        if first != b'[' {
            let entry = page_bottoms.entry(cur_page).or_insert(f64::NEG_INFINITY);
            if v_bp > *entry {
                *entry = v_bp;
            }
            page_box_vs.entry(cur_page).or_default().push(v_bp);
        }
    }

    for lines in lines_by_tag.values_mut() {
        lines.sort_unstable();
    }

    ParsedSyncTex {
        inputs,
        by_line,
        hbox_last_by_line,
        lines_by_tag,
        page_bottoms,
        page_box_vs,
        max_page,
    }
}

impl ParsedSyncTex {
    pub fn to_json(&self) -> Value {
        let mut inputs = Map::new();
        for (&t, p) in &self.inputs {
            inputs.insert(t.to_string(), Value::String(p.clone()));
        }
        let mut by_line = Map::new();
        for (&(t, ln), b) in &self.by_line {
            by_line.insert(format!("{t},{ln}"), b.to_value());
        }
        let mut hbox_last = Map::new();
        for (&(t, ln), b) in &self.hbox_last_by_line {
            hbox_last.insert(format!("{t},{ln}"), b.to_value());
        }
        let mut lines_by_tag = Map::new();
        for (&t, lns) in &self.lines_by_tag {
            lines_by_tag.insert(t.to_string(), json!(lns));
        }
        let mut page_bottoms = Map::new();
        for (&p, &v) in &self.page_bottoms {
            page_bottoms.insert(p.to_string(), json!(v));
        }
        let mut page_box_vs = Map::new();
        for (&p, vs) in &self.page_box_vs {
            page_box_vs.insert(p.to_string(), json!(vs));
        }
        json!({
            "inputs": Value::Object(inputs),
            "by_line": Value::Object(by_line),
            "hbox_last_by_line": Value::Object(hbox_last),
            "lines_by_tag": Value::Object(lines_by_tag),
            "page_bottoms": Value::Object(page_bottoms),
            "page_box_vs": Value::Object(page_box_vs),
            "max_page": self.max_page,
        })
    }

    pub fn body_bottom_on_page(&self, page: i64, text_bottom: Option<f64>) -> Option<f64> {
        let Some(vs) = self.page_box_vs.get(&page) else {
            return self.page_bottoms.get(&page).copied();
        };
        if vs.is_empty() {
            return self.page_bottoms.get(&page).copied();
        }
        match text_bottom {
            None => vs.iter().copied().reduce(f64::max),
            Some(tb) => vs
                .iter()
                .copied()
                .filter(|&v| v <= tb + BODY_BOTTOM_EPS_BP)
                .reduce(f64::max),
        }
    }

    pub fn tags_for_label(&self, label: &str) -> Vec<i64> {
        let norm = |s: &str| -> String {
            s.replace("/./", "/")
                .trim_start_matches(['.', '/'])
                .to_string()
        };
        let target = norm(label);
        let mut tags: Vec<i64> = self
            .inputs
            .iter()
            .filter_map(|(&t, p)| if norm(p) == target { Some(t) } else { None })
            .collect();
        if tags.is_empty() {
            let base = target.rsplit('/').next().unwrap_or(&target);
            tags = self
                .inputs
                .iter()
                .filter_map(|(&t, p)| {
                    let np = norm(p);
                    if np.rsplit('/').next().unwrap_or(&np) == base {
                        Some(t)
                    } else {
                        None
                    }
                })
                .collect();
        }
        tags.sort_unstable();
        tags
    }

    pub fn box_for_line(&self, tag: i64, line: i64) -> Option<&SyncTexBox> {
        self.hbox_last_by_line
            .get(&(tag, line))
            .or_else(|| self.by_line.get(&(tag, line)))
    }

    pub fn page_for_line(&self, tags: &[i64], line: i64) -> Option<i64> {
        for &t in tags {
            if let Some(rec) = self.box_for_line(t, line) {
                return Some(rec.page);
            }
        }
        for &t in tags {
            let Some(boxed) = self.lines_by_tag.get(&t) else {
                continue;
            };
            if boxed.is_empty() {
                continue;
            }
            let i = boxed.partition_point(|&x| x < line);
            let mut cands = Vec::with_capacity(2);
            if i < boxed.len() {
                cands.push(boxed[i]);
            }
            if i > 0 {
                cands.push(boxed[i - 1]);
            }
            if let Some(&best) = cands.iter().min_by_key(|&&ln| ((ln - line).abs(), -ln)) {
                if let Some(b) = self.box_for_line(t, best) {
                    return Some(b.page);
                }
            }
        }
        None
    }
}

fn normpath_posix(label: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let is_abs = label.starts_with('/');
    for seg in label.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|&p| p != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        if is_abs {
            "/".to_string()
        } else {
            ".".to_string()
        }
    } else if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

pub fn synctex_locate(raw: &str, build_id: &str, file: &str, line: i64) -> Value {
    let parsed = parse_synctex_struct(raw);
    let mut best: Option<((i64, i64, i64), &SyncTexBox)> = None;
    for (&tag, label) in &parsed.inputs {
        if normpath_posix(label).replace('\\', "/") != file {
            continue;
        }
        if let Some(lines) = parsed.lines_by_tag.get(&tag) {
            for &source_line in lines {
                if let Some(b) = parsed.box_for_line(tag, source_line) {
                    let key = ((source_line - line).abs(), -source_line, tag);
                    if best.is_none_or(|(best_key, _)| key < best_key) {
                        best = Some((key, b));
                    }
                }
            }
        }
    }
    if let Some((_, b)) = best {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": b.page,
            "rects": [{
                "page": b.page,
                "h": b.h.max(0.0),
                "v": (b.v - b.height).max(0.0),
                "width": b.width.max(0.0),
                "height": b.height.max(0.0),
            }],
        })
    } else {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": Value::Null,
            "rects": [],
        })
    }
}

pub fn synctex_inverse(raw: &str, build_id: &str, page: i64, h: f64, v: f64) -> Value {
    let parsed = parse_synctex_struct(raw);
    let mut best: Option<((f64, f64, i64), String, i64)> = None;
    for (&(tag, source_line), b) in &parsed.by_line {
        if b.page != page {
            continue;
        }
        let label = parsed.inputs.get(&tag).map(String::as_str).unwrap_or("");
        if label.is_empty() || label.starts_with("@toolchain/") {
            continue;
        }
        let top = b.v - b.height;
        let bottom = b.v;
        let left = b.h;
        let right = b.h + b.width;
        let dy = if top <= v && v <= bottom {
            0.0
        } else {
            (v - top).abs().min((v - bottom).abs())
        };
        let dx = if left <= h && h <= right {
            0.0
        } else {
            (h - left).abs().min((h - right).abs())
        };
        let better = match &best {
            None => true,
            Some(((bdy, bdx, bln), _, _)) => {
                (dy < *bdy)
                    || ((dy - *bdy).abs() == 0.0 && dx < *bdx)
                    || ((dy - *bdy).abs() == 0.0 && (dx - *bdx).abs() == 0.0 && source_line < *bln)
            }
        };
        if better {
            best = Some(((dy, dx, source_line), label.to_string(), source_line));
        }
    }
    if let Some((_, label, ln)) = best {
        json!({
            "build_id": build_id,
            "page": page,
            "file": label.chars().take(1024).collect::<String>(),
            "line": ln,
        })
    } else {
        json!({
            "build_id": build_id,
            "page": page,
            "file": "",
            "line": Value::Null,
        })
    }
}

// Section scanning (latex_layout)
fn layout_section_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)\\(part|chapter|section|subsection|subsubsection|paragraph|subparagraph)\s*(\*?)\s*(?:\[[^\]]*\]\s*)?\{")
            .expect("static regex")
    })
}

pub fn extract_braced_escaped(content: &str, open_byte_idx: usize) -> Option<(String, usize)> {
    let bytes = content.as_bytes();
    if open_byte_idx >= bytes.len() || bytes[open_byte_idx] != b'{' {
        return None;
    }
    let mut depth = 1usize;
    let mut i = open_byte_idx + 1;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if b == b'\\' && i + 1 < n {
            // Advance past backslash and next UTF-8 character.
            let next_len = content[i + 1..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            i += 1 + next_len;
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some((content[open_byte_idx + 1..i].to_string(), i + 1));
            }
        }
        i += 1;
    }
    None
}

pub fn iter_section_headings(text: &str) -> Vec<(i64, String, String)> {
    let mut out = Vec::new();
    for caps in layout_section_pattern().captures_iter(text) {
        let full = caps.get_match();
        let title = extract_braced_escaped(text, full.end() - 1)
            .map(|(t, _)| t)
            .unwrap_or_default();
        out.push((line_at(text, full.start()), caps[1].to_string(), title));
    }
    out
}

fn section_depth(sec_type: &str) -> usize {
    match sec_type {
        "part" | "chapter" | "section" => 0,
        "subsection" => 1,
        "subsubsection" => 2,
        "paragraph" => 3,
        "subparagraph" => 4,
        _ => 0,
    }
}

pub fn format_section_page_map(result: &Value) -> String {
    let Some(obj) = result.as_object() else {
        return String::new();
    };
    if let Some(err) = obj.get("error").and_then(Value::as_str) {
        if !err.is_empty() {
            return format!("Error: {err}");
        }
    }
    let root = obj.get("root").and_then(Value::as_str);
    let root_repr = match root {
        Some(s) => format!("'{s}'"),
        None => "None".to_string(),
    };
    let pages_str = match obj.get("pages") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => "?".to_string(),
    };
    let status_str = obj.get("status").and_then(Value::as_str).unwrap_or("?");
    let mut lines = vec![
        format!("Layout map — root {root_repr}, total {pages_str} page(s), status={status_str}"),
        String::new(),
    ];
    let sections = obj.get("sections").and_then(Value::as_array);
    if sections.map(|s| s.is_empty()).unwrap_or(true) {
        lines.push("(no sectioning commands found in the root file)".to_string());
    }
    if let Some(secs) = sections {
        for s in secs {
            if let Some(so) = s.as_object() {
                let pg = match so.get("page") {
                    Some(Value::Number(n)) => n.to_string(),
                    _ => "?".to_string(),
                };
                let stype = so.get("type").and_then(Value::as_str).unwrap_or("");
                let title = so.get("title").and_then(Value::as_str).unwrap_or("");
                let ln = so.get("line").and_then(Value::as_i64).unwrap_or(0);
                let indent = "  ".repeat(section_depth(stype));
                lines.push(format!(
                    "  p.{pg:<3} {indent}\\{stype}{{{title}}}  (line {ln})"
                ));
            }
        }
    }
    if let Some(unres) = obj.get("unresolved").and_then(Value::as_i64) {
        if unres > 0 {
            lines.push(String::new());
            lines.push(format!(
                "  Note: {unres} line(s) unresolved (p.?) — typically commented-out or box-less headings."
            ));
        }
    }
    if let Some(ph) = obj.get("page_height_pt").and_then(Value::as_f64) {
        if ph != 0.0 {
            let src = obj
                .get("page_height_source")
                .and_then(Value::as_str)
                .unwrap_or("");
            let measured = if src == "mediabox" {
                "measured from PDF MediaBox".to_string()
            } else {
                format!("ASSUMED ({src})")
            };
            lines.push(String::new());
            lines.push(format!("  Page height: {ph} pt ({measured})"));
        }
    }
    if let Some(end) = obj.get("end").and_then(Value::as_object) {
        let ep = end.get("page").and_then(Value::as_i64).unwrap_or(0);
        let ta_rem = end.get("text_area_remaining_pt").and_then(Value::as_f64);
        let ta_fill = end.get("text_area_fill_pct").and_then(Value::as_f64);
        let fill = end.get("fill_pct").and_then(Value::as_f64);
        let rem = end.get("remaining_pt").and_then(Value::as_f64);
        let v_str = end
            .get("v")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "None".to_string());
        let bsrc = end
            .get("bottom_source")
            .and_then(Value::as_str)
            .unwrap_or("synctex");
        if let Some(tr) = ta_rem {
            let tf = ta_fill.unwrap_or(0.0);
            let approx_lines = ((tr / 11.0).floor() as i64).max(0);
            lines.push(format!(
                "  Last page (p.{ep}) text area is ~{tf}% full — ≈{tr} pt of body space remain (bottom margin excluded; roughly {approx_lines} more line(s) at ≈11-12 pt/line)"
            ));
            if let Some(f) = fill {
                let r = rem.unwrap_or(0.0);
                lines.push(format!(
                    "    (physical page incl. margin: ~{f}% full, ≈{r} pt; last baseline v={v_str} pt from top, source={bsrc})"
                ));
            }
        } else if let Some(f) = fill {
            let r = rem.unwrap_or(0.0);
            lines.push(format!(
                "  Last page (p.{ep}) is ~{f}% full — ≈{r} pt remain (includes bottom margin; geometry not reported; last baseline v={v_str} pt from top)"
            ));
        }
    }
    if let Some(errs) = obj.get("errors").and_then(Value::as_array) {
        if !errs.is_empty() {
            lines.push(String::new());
            lines.push("  Compile errors (first few):".to_string());
            for e in errs.iter().take(5) {
                if let Some(es) = e.as_str() {
                    lines.push(format!("    {es}"));
                }
            }
        }
    }
    lines.join("\n")
}

// builds/layout section rows + end calculation
fn build_layout_section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(part|chapter|section|subsection|subsubsection|paragraph)\*?\s*(?:\[[^\]]{0,300}\])?\s*\{([^{}]{1,300})\}")
            .expect("static regex")
    })
}

pub fn build_layout_compute(
    synctex_raw: &str,
    sources: &Map<String, Value>,
    page_height: Option<f64>,
    log_text: Option<&str>,
) -> Value {
    let parsed = parse_synctex_struct(synctex_raw);
    let pages = parsed.max_page;

    let mut sorted_keys: Vec<&String> = sources.keys().collect();
    sorted_keys.sort();

    let mut rows: Vec<Value> = Vec::new();
    'outer: for path in sorted_keys {
        let Some(text) = sources.get(path).and_then(Value::as_str) else {
            continue;
        };
        let stripped = strip_tex_comments(text);
        let tags = parsed.tags_for_label(path);
        if tags.is_empty() {
            continue;
        }
        for caps in build_layout_section_re().captures_iter(&stripped) {
            let line = line_at(&stripped, caps.get_match().start());
            let Some(page) = parsed.page_for_line(&tags, line) else {
                continue;
            };
            let title: String = caps[2].trim().chars().take(160).collect();
            rows.push(json!({
                "level": &caps[1],
                "title": title,
                "file": path,
                "line": line,
                "page": page,
            }));
            if rows.len() >= 128 {
                break 'outer;
            }
        }
    }

    let text_bottom =
        log_text.and_then(|lt| text_block_bottom_bp(&parse_geometry_fields(Some(lt))));
    let end = if pages > 0 {
        if let Some(body_bottom) = parsed.body_bottom_on_page(pages, text_bottom) {
            if let Some(ph) = page_height.filter(|&h| h > 0.0) {
                let fullness = (body_bottom / ph).clamp(0.0, 1.0);
                let round4 = |x: f64| (x * 10000.0).round() / 10000.0;
                let fullness_text = text_bottom
                    .filter(|&tb| tb != 0.0)
                    .map(|tb| round4(body_bottom / tb));
                json!({
                    "page": pages,
                    "fullness_page": round4(fullness),
                    "fullness_text": fullness_text,
                })
            } else {
                json!({
                    "page": pages,
                    "fullness_page": Value::Null,
                    "fullness_text": Value::Null,
                })
            }
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    json!({
        "pages": pages,
        "sections": rows,
        "end": end,
    })
}

// ── SourceRecords validation (packages/tofu-paper/src) ────────────────

fn is_windows_reserved_part(part: &str) -> bool {
    // Matches Python 3.12 `PureWindowsPath(part).is_reserved()`
    let trimmed = part.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    if upper.len() == 4 && (upper.starts_with("COM") || upper.starts_with("LPT")) {
        let last = upper.as_bytes()[3];
        if (b'1'..=b'9').contains(&last) {
            return true;
        }
    }
    // Python 3.12 also flags superscript digits ¹, ², ³ on COM/LPT
    if let Some(rest) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    {
        if matches!(rest, "\u{00b9}" | "\u{00b2}" | "\u{00b3}") {
            return true;
        }
    }
    false
}

fn pure_posix_as_str(path: &str) -> Option<(Vec<&str>, String)> {
    if path.is_empty() || path.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.is_empty() {
        return None;
    }
    let normalized = parts.join("/");
    Some((parts, normalized))
}

pub fn validate_source_records(files: &[Value], main_file: &str) -> PaperResult<Value> {
    if files.is_empty() {
        return Err(PaperError::build_error(
            "source_limit",
            "Choose a nonempty source tree",
        ));
    }
    let mut names: HashSet<String> = HashSet::new();
    let mut records: Vec<(String, String, usize, String)> = Vec::new();

    for row in files {
        let Some(obj) = row.as_object() else {
            return Err(PaperError::build_error(
                "source_path",
                "Source records must be objects",
            ));
        };
        let (Some(path), Some(content)) = (
            obj.get("path").and_then(Value::as_str),
            obj.get("content").and_then(Value::as_str),
        ) else {
            return Err(PaperError::build_error(
                "source_path",
                "Source records require exact text and relative paths",
            ));
        };
        let parsed = pure_posix_as_str(path);
        let invalid = match parsed {
            None => true,
            Some((ref parts, ref norm)) => {
                path.chars().count() > 240
                    || path.contains(':')
                    || path.contains('\\')
                    || path.contains('\0')
                    || parts.contains(&"..")
                    || norm != path
                    || names.contains(&path.to_lowercase())
                    || parts.iter().any(|p| is_windows_reserved_part(p))
            }
        };
        if invalid {
            return Err(PaperError::build_error(
                "source_path",
                "Source paths must be distinct portable relative files",
            ));
        }
        names.insert(path.to_lowercase());
        let bytes = content.as_bytes();
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha = hex::encode(hasher.finalize());
        records.push((path.to_string(), content.to_string(), bytes.len(), sha));
    }

    if !records.iter().any(|(p, _, _, _)| p == main_file) {
        return Err(PaperError::build_error(
            "main_file",
            "Choose a main file from the exact source tree",
        ));
    }

    for (path, _, _, _) in &records {
        let mut cur = path.as_str();
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if names.contains(&cur.to_lowercase()) {
                return Err(PaperError::build_error(
                    "source_path",
                    "A source file cannot also be a directory",
                ));
            }
        }
    }

    records.sort_by(|a, b| a.0.cmp(&b.0));

    let manifest: Vec<Value> = records
        .iter()
        .map(|(path, _, size_bytes, sha)| {
            json!({
                "path": path,
                "sha256": sha,
                "size_bytes": size_bytes,
            })
        })
        .collect();

    // Canonical manifest_digest matches `json.dumps(ordered, sort_keys=True, separators=(',', ':'))`
    let digest_json = serde_json::to_string(&manifest).unwrap_or_default();
    let mut dig_hasher = Sha256::new();
    dig_hasher.update(digest_json.as_bytes());
    let manifest_digest = hex::encode(dig_hasher.finalize());

    let sorted_files: Vec<Value> = records
        .into_iter()
        .map(|(path, content, _, _)| json!([path, content]))
        .collect();

    Ok(json!({
        "files": sorted_files,
        "main_file": main_file,
        "manifest": manifest,
        "manifest_digest": manifest_digest,
    }))
}

// ── Deep Pass 2: LaTeX Layout & Submission Checks Directory/SyncTeX Ops ──

const CHECK_SOURCE_BUDGET_BYTES: usize = 8 * 1024 * 1024;
const CHECK_MAX_SOURCE_FILES: usize = 256;
const CHECK_MAX_SCAN_ENTRIES: usize = 4096;
const CHECK_MAX_ROWS: usize = 64;
const CHECK_MAX_ROWS_PER_RULE: usize = 16;
const ASSUMED_LETTER_HEIGHT_PT: f64 = 792.0;

const CHECK_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".tofu",
    ".texlive",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "build",
    "dist",
    "out",
    "output",
];

const GRAPHIC_EXTENSIONS: &[&str] = &[
    ".pdf", ".png", ".jpg", ".jpeg", ".eps", ".ps", ".gif", ".bmp", ".tiff", ".tif", ".svg",
];

fn mediabox_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"/MediaBox\s*\[\s*([\d.+-]+)\s+([\d.+-]+)\s+([\d.+-]+)\s+([\d.+-]+)\s*\]")
            .expect("valid mediabox regex")
    })
}

fn pdf_page_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/Type\s*/Page").expect("valid pdf page regex"))
}

fn end_document_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\end\{document\}").expect("valid end document regex"))
}

fn make_check_row(
    severity: &str,
    code: &str,
    message: &str,
    file: &str,
    line: Option<i64>,
) -> Value {
    let msg: String = message.chars().take(2000).collect();
    let f: String = file.chars().take(512).collect();
    json!({
        "severity": severity,
        "code": code,
        "message": msg,
        "file": f,
        "line": line,
    })
}

fn check_severity_rank(sev: &str) -> u8 {
    match sev {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    }
}

/// Op: `find_compile_root_in_dir`
pub fn find_compile_root_in_dir(workdir: &str) -> PaperResult<Value> {
    let wd = std::path::Path::new(workdir);
    let mut tex_files: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(wd) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension()
                .map(|e| e.to_string_lossy().eq_ignore_ascii_case("tex"))
                .unwrap_or(false)
                && p.is_file()
            {
                tex_files.push(p);
            }
        }
    }
    tex_files.sort();
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for tex in tex_files {
        if let Ok(bytes) = std::fs::read(&tex) {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains("\\documentclass") {
                candidates.push(tex);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(json!({
            "found": false,
            "path": Value::Null,
            "name": Value::Null,
            "stem": Value::Null,
            "error": format!("no .tex with \\documentclass under {workdir}"),
        }));
    }
    let mut chosen = candidates[0].clone();
    'outer: for preferred in ["main.tex", "Main.tex", "paper.tex", "Thesis.tex"] {
        for c in &candidates {
            if c.file_name().and_then(|n| n.to_str()) == Some(preferred) {
                chosen = c.clone();
                break 'outer;
            }
        }
    }
    let name = chosen
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = chosen
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(json!({
        "found": true,
        "path": chosen.to_string_lossy(),
        "name": name,
        "stem": stem,
        "error": "",
    }))
}

/// Recognize the final PDF cross-reference envelope in a locally retained file.
pub fn has_pdf_cross_reference(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"%PDF-") {
        return false;
    }
    let Some(body) = bytes.trim_ascii_end().strip_suffix(b"%%EOF") else {
        return false;
    };
    let marker = b"startxref";
    let Some(startxref) = body.windows(marker.len()).rposition(|part| part == marker) else {
        return false;
    };
    let decimal = |token: &[u8]| {
        std::str::from_utf8(token)
            .ok()
            .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|text| text.parse::<usize>().ok())
    };
    let Some(offset) =
        decimal(body[startxref + marker.len()..].trim_ascii()).filter(|offset| *offset < startxref)
    else {
        return false;
    };
    let xref = &body[offset..startxref];
    let contains = |part: &[u8]| xref.windows(part.len()).any(|window| window == part);
    if !(contains(b"/Root") || contains(b"/Prev")) {
        return false;
    }
    let mut words = xref
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty());
    match words.next() {
        Some(b"xref") => {
            words.next().and_then(decimal).is_some()
                && words
                    .next()
                    .and_then(decimal)
                    .is_some_and(|count| count > 0)
                && contains(b"trailer")
        }
        Some(object_number) if decimal(object_number).is_some() => {
            words.next().and_then(decimal).is_some()
                && words.next() == Some(b"obj")
                && contains(b"/Type")
                && contains(b"/XRef")
                && contains(b"stream")
                && contains(b"endstream")
        }
        _ => false,
    }
}

fn count_pdf_pages_in_latin1(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut count = 0usize;
    for m in pdf_page_re().find_iter(s) {
        let next = bytes.get(m.end()).copied();
        if next != Some(b's') {
            count += 1;
        }
    }
    if count > 0 {
        Some(count)
    } else {
        None
    }
}

/// Op: `pages_from_pdf_bytes`
pub fn pages_from_pdf_bytes(payload: &Value) -> PaperResult<Value> {
    let text: String = if let Some(path) = payload.get("pdf_path").and_then(Value::as_str) {
        let bytes = std::fs::read(path).unwrap_or_default();
        bytes.iter().map(|&b| b as char).collect()
    } else if let Some(b64) = payload.get("data_b64").and_then(Value::as_str) {
        let bytes = crate::build_ops::base64_decode_strict(b64).unwrap_or_default();
        bytes.iter().map(|&b| b as char).collect()
    } else {
        payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Ok(match count_pdf_pages_in_latin1(&text) {
        Some(n) => json!(n),
        None => Value::Null,
    })
}

fn mediabox_height_in_str(s: &str) -> Option<f64> {
    let cap = mediabox_re().captures(s)?;
    let y0: f64 = cap.get(2)?.as_str().parse().ok()?;
    let y1: f64 = cap.get(4)?.as_str().parse().ok()?;
    let h = y1 - y0;
    if h.is_finite() && h > 0.0 {
        Some(h)
    } else {
        None
    }
}

/// Op: `parse_mediabox_height_text`
pub fn parse_mediabox_height_text(payload: &Value) -> PaperResult<Value> {
    if let Some(path) = payload.get("pdf_path").and_then(Value::as_str) {
        if let Ok(bytes) = std::fs::read(path) {
            let latin1: String = bytes.iter().map(|&b| b as char).collect();
            if let Some(h) = mediabox_height_in_str(&latin1) {
                return Ok(json!(h));
            }
        }
    }
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        if let Some(h) = mediabox_height_in_str(text) {
            return Ok(json!(h));
        }
    }
    if let Some(chunks) = payload.get("chunks").and_then(Value::as_array) {
        for chunk in chunks {
            if let Some(s) = chunk.as_str() {
                if let Some(h) = mediabox_height_in_str(s) {
                    return Ok(json!(h));
                }
            }
        }
    }
    Ok(Value::Null)
}

/// Op: `synctex_body_bottom`
pub fn synctex_body_bottom(payload: &Value) -> PaperResult<Value> {
    let page = payload.get("page").and_then(Value::as_i64).unwrap_or(0);
    let text_bottom = payload.get("text_bottom").and_then(Value::as_f64);
    let page_key = page.to_string();

    if let Some(raw) = payload.get("raw").and_then(Value::as_str) {
        let parsed = parse_synctex_struct(raw);
        return Ok(match parsed.body_bottom_on_page(page, text_bottom) {
            Some(v) => json!(v),
            None => Value::Null,
        });
    }

    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let vs_opt = parsed
        .get("page_box_vs")
        .and_then(Value::as_object)
        .and_then(|m| m.get(&page_key))
        .and_then(Value::as_array);

    if let Some(vs) = vs_opt {
        if !vs.is_empty() {
            let vals: Vec<f64> = vs.iter().filter_map(Value::as_f64).collect();
            let result = match text_bottom {
                None => vals.into_iter().reduce(f64::max),
                Some(tb) => vals.into_iter().filter(|&v| v <= tb + 3.0).reduce(f64::max),
            };
            return Ok(match result {
                Some(v) => json!(v),
                None => Value::Null,
            });
        }
    }

    let fallback = parsed
        .get("page_bottoms")
        .and_then(Value::as_object)
        .and_then(|m| m.get(&page_key))
        .and_then(Value::as_f64);
    Ok(match fallback {
        Some(v) => json!(v),
        None => Value::Null,
    })
}

/// Op: `synctex_tags_for_label`
pub fn synctex_tags_for_label(payload: &Value) -> PaperResult<Value> {
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    let norm = |s: &str| -> String {
        s.replace("/./", "/")
            .trim_start_matches(['.', '/'])
            .to_string()
    };
    let target = norm(label);
    let inputs = payload
        .get("inputs")
        .or_else(|| payload.get("parsed").and_then(|p| p.get("inputs")))
        .and_then(Value::as_object);

    let Some(map) = inputs else {
        return Ok(json!([]));
    };

    let mut pairs: Vec<(i64, String)> = map
        .iter()
        .filter_map(|(k, v)| Some((k.parse::<i64>().ok()?, v.as_str()?.to_string())))
        .collect();
    pairs.sort_by_key(|(t, _)| *t);

    let mut tags: Vec<i64> = pairs
        .iter()
        .filter_map(|(t, p)| if norm(p) == target { Some(*t) } else { None })
        .collect();
    if tags.is_empty() {
        let base = target.rsplit('/').next().unwrap_or("");
        tags = pairs
            .iter()
            .filter_map(|(t, p)| {
                let np = norm(p);
                if np.rsplit('/').next().unwrap_or("") == base {
                    Some(*t)
                } else {
                    None
                }
            })
            .collect();
    }
    Ok(json!(tags))
}

/// Op: `synctex_page_for_line`
pub fn synctex_page_for_line(payload: &Value) -> PaperResult<Value> {
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let line = payload.get("line").and_then(Value::as_i64).unwrap_or(0);
    let tags: Vec<i64> = payload
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    let hbox = parsed.get("hbox_last_by_line").and_then(Value::as_object);
    let by_line = parsed.get("by_line").and_then(Value::as_object);
    let lines_by_tag = parsed.get("lines_by_tag").and_then(Value::as_object);

    let lookup_page = |tag: i64, ln: i64| -> Option<i64> {
        let key = format!("{tag},{ln}");
        hbox.and_then(|m| m.get(&key))
            .or_else(|| by_line.and_then(|m| m.get(&key)))
            .and_then(|rec| rec.get("page"))
            .and_then(Value::as_i64)
    };

    for &t in &tags {
        if let Some(p) = lookup_page(t, line) {
            return Ok(json!(p));
        }
    }
    for &t in &tags {
        let key = t.to_string();
        let Some(boxed_arr) = lines_by_tag
            .and_then(|m| m.get(&key))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let boxed: Vec<i64> = boxed_arr.iter().filter_map(Value::as_i64).collect();
        if boxed.is_empty() {
            continue;
        }
        let idx = boxed.partition_point(|&x| x < line);
        let mut cands: Vec<i64> = Vec::new();
        if idx < boxed.len() {
            cands.push(boxed[idx]);
        }
        if idx > 0 {
            cands.push(boxed[idx - 1]);
        }
        if let Some(&best) = cands.iter().min_by_key(|&&ln| ((ln - line).abs(), -ln)) {
            if let Some(p) = lookup_page(t, best) {
                return Ok(json!(p));
            }
        }
    }
    Ok(Value::Null)
}

/// Op: `finalize_section_page_map_end`
pub fn finalize_section_page_map_end(payload: &Value) -> PaperResult<Value> {
    let end_line = payload.get("end_line").and_then(Value::as_i64).unwrap_or(0);
    let end_page = payload.get("end_page").and_then(Value::as_i64);
    let Some(v) = payload.get("v").and_then(Value::as_f64) else {
        return Ok(Value::Null);
    };
    let bottom_source = payload
        .get("bottom_source")
        .and_then(Value::as_str)
        .unwrap_or("synctex");
    let page_height = payload.get("page_height").and_then(Value::as_f64);
    let text_bottom = payload.get("text_bottom").and_then(Value::as_f64);

    let mut end = Map::new();
    end.insert("line".to_string(), json!(end_line));
    end.insert("page".to_string(), json!(end_page));
    end.insert("v".to_string(), json!(crate::paper_tools::py_round(v, 3)));
    end.insert(
        "bottom_source".to_string(),
        Value::String(bottom_source.to_string()),
    );
    if let Some(ph) = page_height.filter(|&x| x != 0.0) {
        end.insert(
            "fill_pct".to_string(),
            json!(crate::paper_tools::py_round(100.0 * v / ph, 1)),
        );
        end.insert(
            "remaining_pt".to_string(),
            json!(crate::paper_tools::py_round(ph - v, 1)),
        );
    }
    if let Some(tb) = text_bottom.filter(|&x| x != 0.0) {
        end.insert(
            "text_area_remaining_pt".to_string(),
            json!(crate::paper_tools::py_round(tb - v, 1)),
        );
        end.insert(
            "text_area_fill_pct".to_string(),
            json!(crate::paper_tools::py_round(100.0 * v / tb, 1)),
        );
    }
    Ok(Value::Object(end))
}

/// Op: `section_page_map_from_dir`
pub fn section_page_map_from_dir(payload: &Value) -> PaperResult<Value> {
    let workdir = payload.get("workdir").and_then(Value::as_str).unwrap_or("");
    let wd = std::path::Path::new(workdir);
    let root_arg = payload
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let root_path = if let Some(r) = root_arg {
        wd.join(r)
    } else {
        let found = find_compile_root_in_dir(workdir)?;
        if !found.get("found").and_then(Value::as_bool).unwrap_or(false) {
            return Err(PaperError::runtime_error(
                found
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no .tex with \\documentclass"),
            ));
        }
        std::path::PathBuf::from(found["path"].as_str().unwrap_or(""))
    };
    let root_name = root_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = root_path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let Some(synctex_raw) = payload.get("synctex_raw").and_then(Value::as_str) else {
        return Ok(json!({
            "error": format!("no {stem}.synctex.gz — compile with -synctex=1 first"),
            "sections": [],
            "end": Value::Null,
        }));
    };
    let parsed = parse_synctex_struct(synctex_raw);

    let source_rel = payload
        .get("file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&root_name);
    let source_path = wd.join(source_rel);
    let Ok(source_bytes) = std::fs::read(&source_path) else {
        return Ok(json!({
            "error": format!("cannot read source {source_rel}"),
            "sections": [],
            "end": Value::Null,
        }));
    };
    let text = String::from_utf8_lossy(&source_bytes).into_owned();

    let mut tags = parsed.tags_for_label(source_rel);
    if tags.is_empty() {
        tags = parsed.tags_for_label(&root_name);
    }

    let log_text = std::fs::read(wd.join(format!("{stem}.log")))
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let pdf_path = wd.join(format!("{stem}.pdf"));
    let pdf_bytes = std::fs::read(&pdf_path).ok();

    let mut pages = pages_from_log_text(log_text.as_deref());
    if pages.is_none() {
        if let Some(ref pb) = pdf_bytes {
            let latin1: String = pb.iter().map(|&b| b as char).collect();
            pages = count_pdf_pages_in_latin1(&latin1).map(|n| n as i64);
        }
    }

    let mut page_height = payload.get("mediabox_height").and_then(Value::as_f64);
    if page_height.is_none() {
        if let Some(ref pb) = pdf_bytes {
            let latin1: String = pb.iter().map(|&b| b as char).collect();
            page_height = mediabox_height_in_str(&latin1);
        }
    }
    let (page_height_val, height_source) = match page_height {
        Some(h) => (h, "mediabox"),
        None => (ASSUMED_LETTER_HEIGHT_PT, "assumed_letter"),
    };

    let geometry_fields = parse_geometry_fields(log_text.as_deref());
    let text_bottom = text_block_bottom_bp(&geometry_fields);
    let text_top = text_block_top_bp(&geometry_fields);

    let mut sections: Vec<Value> = Vec::new();
    let mut n_failed: usize = 0;
    for (line_no, sec_type, title) in iter_section_headings(&text) {
        let page = if !tags.is_empty() {
            parsed.page_for_line(&tags, line_no)
        } else {
            None
        };
        if page.is_none() {
            n_failed += 1;
        }
        sections.push(json!({
            "type": sec_type,
            "title": title,
            "line": line_no,
            "page": page,
        }));
    }

    let mut end_val = Value::Null;
    let mut end_line_out: Option<i64> = None;
    let mut end_page_out: Option<i64> = None;
    if let Some(m) = end_document_re().find(&text) {
        let end_line = text[..m.start()].bytes().filter(|&b| b == b'\n').count() as i64 + 1;
        let end_page = if parsed.max_page > 0 {
            Some(parsed.max_page)
        } else {
            pages
        };
        end_line_out = Some(end_line);
        end_page_out = end_page;
        let mut v = end_page.and_then(|ep| parsed.body_bottom_on_page(ep, text_bottom));
        let mut bottom_source = "synctex";
        if let Some(pdf_v) = payload.get("pdf_content_bottom").and_then(Value::as_f64) {
            v = Some(pdf_v);
            bottom_source = "pdf";
        }
        if let Some(v_num) = v {
            end_val = finalize_section_page_map_end(&json!({
                "end_line": end_line,
                "end_page": end_page,
                "v": v_num,
                "bottom_source": bottom_source,
                "page_height": page_height_val,
                "text_bottom": text_bottom,
            }))?;
        }
    }

    Ok(json!({
        "report": {
            "pages": pages,
            "page_height_pt": crate::paper_tools::py_round(page_height_val, 2),
            "page_height_source": height_source,
            "text_area_bottom_pt": text_bottom.map(|tb| crate::paper_tools::py_round(tb, 2)),
            "root": source_rel,
            "engine": "synctex-offline-local",
            "sections": sections,
            "end": end_val,
            "unresolved": n_failed,
        },
        "meta": {
            "stem": stem,
            "pdf_exists": pdf_bytes.is_some(),
            "end_line": end_line_out,
            "end_page": end_page_out,
            "page_height": page_height_val,
            "text_bottom": text_bottom,
            "text_top": text_top,
        }
    }))
}

type ScannedSourceTriple = (String, String, String);

fn scan_tex_sources_dir_inner(
    root: &std::path::Path,
    budget_bytes: usize,
) -> PaperResult<(Vec<ScannedSourceTriple>, Vec<ScannedSourceTriple>)> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| PaperError::build_error("source_path", "Source root is unavailable"))?;
    let skip_set: HashSet<&str> = CHECK_SKIP_DIRS.iter().copied().collect();
    let mut tex: Vec<ScannedSourceTriple> = Vec::new();
    let mut bibs: Vec<ScannedSourceTriple> = Vec::new();
    let mut used_bytes: usize = 0;
    let mut entries: usize = 0;

    fn visit(
        path: &std::path::Path,
        depth: usize,
        canon_root: &std::path::Path,
        budget_bytes: usize,
        skip_set: &HashSet<&str>,
        tex: &mut Vec<ScannedSourceTriple>,
        bibs: &mut Vec<ScannedSourceTriple>,
        used_bytes: &mut usize,
        entries: &mut usize,
    ) {
        if depth > 24
            || *used_bytes > budget_bytes
            || tex.len() + bibs.len() >= CHECK_MAX_SOURCE_FILES
        {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.file_type().is_dir() {
            let Ok(rd) = std::fs::read_dir(path) else {
                return;
            };
            for child in rd.flatten() {
                *entries += 1;
                if *entries > CHECK_MAX_SCAN_ENTRIES {
                    return;
                }
                let name = child.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || skip_set.contains(name.as_str()) {
                    continue;
                }
                visit(
                    &child.path(),
                    depth + 1,
                    canon_root,
                    budget_bytes,
                    skip_set,
                    tex,
                    bibs,
                    used_bytes,
                    entries,
                );
            }
            return;
        }
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        if ext != ".tex" && ext != ".ltx" && ext != ".bib" {
            return;
        }
        let Ok(resolved) = std::fs::canonicalize(path) else {
            return;
        };
        if !resolved.starts_with(canon_root) || *used_bytes > budget_bytes {
            return;
        }
        let remaining = budget_bytes.saturating_sub(*used_bytes).saturating_add(1);
        if meta.len() as usize > remaining {
            return;
        }
        let Ok(data) = std::fs::read(&resolved) else {
            return;
        };
        if data.len() > remaining {
            return;
        }
        *used_bytes += data.len();
        let relative = resolved
            .strip_prefix(canon_root)
            .map(|p| {
                p.components()
                    .filter_map(|c| match c {
                        std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default();
        let raw = String::from_utf8_lossy(&data).into_owned();
        if ext == ".bib" {
            bibs.push((relative, raw.clone(), raw));
        } else {
            let stripped = crate::bib_citations::strip_tex_comments(&raw);
            tex.push((relative, raw, stripped));
        }
    }

    visit(
        &canon_root,
        0,
        &canon_root,
        budget_bytes,
        &skip_set,
        &mut tex,
        &mut bibs,
        &mut used_bytes,
        &mut entries,
    );
    tex.sort_by(|a, b| a.0.cmp(&b.0));
    bibs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((tex, bibs))
}

/// Op: `scan_tex_sources_dir`
pub fn scan_tex_sources_dir(payload: &Value) -> PaperResult<Value> {
    let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
    let budget_bytes = payload
        .get("budget_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(CHECK_SOURCE_BUDGET_BYTES);
    let (tex, bibs) = scan_tex_sources_dir_inner(std::path::Path::new(root), budget_bytes)?;
    let tex_json: Vec<Value> = tex
        .into_iter()
        .map(|(path, raw, text)| json!({"path": path, "raw": raw, "text": text}))
        .collect();
    let bibs_json: Vec<Value> = bibs
        .into_iter()
        .map(|(path, raw, text)| json!({"path": path, "raw": raw, "text": text}))
        .collect();
    Ok(json!({
        "tex": tex_json,
        "bibs": bibs_json,
    }))
}

fn graphics_resolvable(dirs: &[std::path::PathBuf], target: &str) -> bool {
    let tp = std::path::Path::new(target);
    let names: Vec<String> = if tp.extension().is_some() {
        vec![target.to_string()]
    } else {
        GRAPHIC_EXTENSIONS
            .iter()
            .map(|ext| format!("{target}{ext}"))
            .collect()
    };
    for dir in dirs {
        for name in &names {
            if let Ok(cand) = std::fs::canonicalize(dir.join(name)) {
                if cand.is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Op: `run_source_checks_dir`
pub fn run_source_checks_dir(payload: &Value) -> PaperResult<Value> {
    let root_str = payload.get("root").and_then(Value::as_str).unwrap_or("");
    let main_file = payload
        .get("main_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let budget_bytes = payload
        .get("budget_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(CHECK_SOURCE_BUDGET_BYTES);

    let root =
        std::fs::canonicalize(root_str).unwrap_or_else(|_| std::path::PathBuf::from(root_str));
    let (tex, bibs) = scan_tex_sources_dir_inner(&root, budget_bytes)?;

    let tex_pairs: Vec<(String, String)> =
        tex.iter().map(|(p, r, _)| (p.clone(), r.clone())).collect();
    let bib_pairs: Vec<(String, String)> = bibs
        .iter()
        .map(|(p, r, _)| (p.clone(), r.clone()))
        .collect();

    let audited = crate::bib_citations::audit_citations_from_texts(&tex_pairs, &bib_pairs, &[]);
    let extra_rows: Vec<Value> = audited
        .into_iter()
        .filter(|row| {
            matches!(
                row.get("code").and_then(Value::as_str),
                Some("undefined_citation" | "undefined_reference")
            )
        })
        .take(CHECK_MAX_ROWS_PER_RULE)
        .collect();

    let res = run_pure_source_checks(&tex_pairs, &extra_rows);

    let mut dirs: Vec<std::path::PathBuf> = vec![root.clone()];
    if let Some(mp) = root.join(main_file).parent() {
        let mpb = mp.to_path_buf();
        if !dirs.contains(&mpb) {
            dirs.push(mpb);
        }
    }
    if let Some(gp_dirs) = res.get("graphicspath_dirs").and_then(Value::as_array) {
        for d in gp_dirs {
            if let Some(ds) = d.as_str() {
                if let Ok(cand) = std::fs::canonicalize(root.join(ds)) {
                    if cand.is_dir() && cand.starts_with(&root) && !dirs.contains(&cand) {
                        dirs.push(cand);
                    }
                }
            }
        }
    }

    let ext_list = GRAPHIC_EXTENSIONS
        .iter()
        .map(|e| &e[1..])
        .collect::<Vec<_>>()
        .join("/.");
    let mut missing_graphics: Vec<Value> = Vec::new();
    if let Some(sites) = res.get("includegraphics_sites").and_then(Value::as_array) {
        for site in sites {
            let target = site.get("target").and_then(Value::as_str).unwrap_or("");
            if !graphics_resolvable(&dirs, target) {
                let file = site.get("file").and_then(Value::as_str).unwrap_or("");
                let line = site.get("line").and_then(Value::as_i64);
                missing_graphics.push(make_check_row(
                    "error",
                    "includegraphics_missing_file",
                    &format!(
                        "\\includegraphics target '{target}' does not resolve under the project (checked .{ext_list} + \\graphicspath)"
                    ),
                    file,
                    line,
                ));
                if missing_graphics.len() >= CHECK_MAX_ROWS_PER_RULE {
                    break;
                }
            }
        }
    }

    let mut rows: Vec<Value> = res
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rows.extend(missing_graphics);
    rows.sort_by(|a, b| {
        let ar = check_severity_rank(a.get("severity").and_then(Value::as_str).unwrap_or(""));
        let br = check_severity_rank(b.get("severity").and_then(Value::as_str).unwrap_or(""));
        let af = a.get("file").and_then(Value::as_str).unwrap_or("");
        let bf = b.get("file").and_then(Value::as_str).unwrap_or("");
        let al = a.get("line").and_then(Value::as_i64).unwrap_or(0);
        let bl = b.get("line").and_then(Value::as_i64).unwrap_or(0);
        ar.cmp(&br)
            .then_with(|| af.cmp(bf))
            .then_with(|| al.cmp(&bl))
    });
    rows.truncate(CHECK_MAX_ROWS);
    Ok(Value::Array(rows))
}

/// Op: `build_pdf_size_page_row`
pub fn build_pdf_size_page_row(payload: &Value) -> PaperResult<Value> {
    let data_len = payload.get("data_len").and_then(Value::as_u64).unwrap_or(0);
    let receipt_pdf_size = payload
        .get("receipt")
        .and_then(|r| r.get("artifacts"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("name").and_then(Value::as_str) == Some("document.pdf"))
                .and_then(|a| a.get("size_bytes"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let size = if receipt_pdf_size > 0 {
        receipt_pdf_size
    } else {
        data_len
    };
    let pages = payload.get("pages").and_then(Value::as_i64).unwrap_or(0);
    let build_id: String = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(12)
        .collect();
    let mib = size as f64 / (1024.0 * 1024.0);
    let page_part = if pages > 0 {
        format!(", {pages} pages")
    } else {
        ", page count unknown (no SyncTeX)".to_string()
    };
    Ok(make_check_row(
        "info",
        "pdf_size_pages",
        &format!("PDF {mib:.2} MiB{page_part} (build {build_id})"),
        "",
        None,
    ))
}

/// Op: `merge_and_cap_check_rows`
pub fn merge_and_cap_check_rows(payload: &Value) -> PaperResult<Value> {
    let max_rows = payload
        .get("max_rows")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(CHECK_MAX_ROWS);
    let should_sort = payload.get("sort").and_then(Value::as_bool).unwrap_or(true);
    let mut rows: Vec<Value> = Vec::new();
    if let Some(groups) = payload.get("row_groups").and_then(Value::as_array) {
        for g in groups {
            if let Some(arr) = g.as_array() {
                rows.extend(arr.iter().cloned());
            }
        }
    }
    if should_sort {
        rows.sort_by(|a, b| {
            let ar = check_severity_rank(a.get("severity").and_then(Value::as_str).unwrap_or(""));
            let br = check_severity_rank(b.get("severity").and_then(Value::as_str).unwrap_or(""));
            let af = a.get("file").and_then(Value::as_str).unwrap_or("");
            let bf = b.get("file").and_then(Value::as_str).unwrap_or("");
            let al = a.get("line").and_then(Value::as_i64).unwrap_or(0);
            let bl = b.get("line").and_then(Value::as_i64).unwrap_or(0);
            ar.cmp(&br)
                .then_with(|| af.cmp(bf))
                .then_with(|| al.cmp(&bl))
        });
    }
    rows.truncate(max_rows);
    Ok(Value::Array(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badboxes_tracks_files_and_skips_box_text() {
        let log = "(./main.tex (./sec1.tex\nOverfull \\hbox (12.5pt too wide) in paragraph at lines 10--14\n[]\\OT1/cmr/m/n/10 (unbalanced parens here\n\nOverfull \\vbox (3.2pt too high) has occurred while \\output is active\n";
        let boxes = overfull_boxes(log);
        assert_eq!(boxes.len(), 2);
        assert_eq!(boxes[0]["file"], "./sec1.tex");
        assert_eq!(boxes[0]["lines"], json!([10, 14]));
        assert_eq!(boxes[1]["where"], "output");
    }

    #[test]
    fn records_rejects_windows_reserved_and_dir_conflict() {
        let err =
            validate_source_records(&[json!({"path": "CON.tex", "content": "hi"})], "CON.tex")
                .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("source_path"));

        let err2 = validate_source_records(
            &[
                json!({"path": "a", "content": "x"}),
                json!({"path": "a/b.tex", "content": "y"}),
            ],
            "a/b.tex",
        )
        .unwrap_err();
        assert_eq!(err2.code.as_deref(), Some("source_path"));
    }

    #[test]
    fn pdf_pages_mediabox_and_size_row() {
        assert_eq!(
            pages_from_pdf_bytes(&json!({"text": "/Type /Pages /Type /Page /Type/Page"})).unwrap(),
            2
        );
        assert_eq!(
            parse_mediabox_height_text(&json!({"text": "/MediaBox [0 0 612 792]"})).unwrap(),
            792.0
        );
        let row = build_pdf_size_page_row(&json!({
            "receipt": {"artifacts": [{"name": "document.pdf", "size_bytes": 1048576}]},
            "data_len": 10,
            "pages": 8,
            "build_id": "abcdef0123456789",
        }))
        .unwrap();
        assert_eq!(row["message"], "PDF 1.00 MiB, 8 pages (build abcdef012345)");
    }

    #[test]
    fn tex_diagnostics_overfull_fonts_images_and_quality_report() {
        let log = "./main.tex:8: LaTeX Error: File `foo.sty' not found.\n\
                   ./main.tex:8: LaTeX Error: File `foo.sty' not found.\n\
                   LaTeX Warning: Citation `bar2025' on page 1 undefined on input line 14.\n\
                   LaTeX Warning: Reference `fig:arch' on page 2 undefined on input line 22.\n\
                   ! Undefined control sequence.\nl.31 \\bogus\n";
        let diags = parse_tex_diagnostics(log, None, None, 10);
        assert_eq!(diags.len(), 4);
        assert_eq!(diags[0]["code"], "missing_package");
        assert_eq!(diags[0]["line"], 8);
        assert_eq!(diags[1]["code"], "undefined_citation");
        assert_eq!(diags[1]["line"], 14);
        assert_eq!(diags[2]["code"], "undefined_reference");
        assert_eq!(diags[2]["line"], 22);
        assert_eq!(diags[3]["code"], "tex_error");
        assert_eq!(diags[3]["line"], 31);

        let ov = overfull_diagnostics(
            "(./main.tex\nOverfull \\hbox (15.2pt too wide) in paragraph at lines 40--44\n",
            None,
            None,
        );
        assert_eq!(ov.len(), 1);
        assert_eq!(ov[0]["code"], "overfull_hbox");
        assert_eq!(ov[0]["file"], "main.tex");
        assert_eq!(ov[0]["line"], 40);

        let pdffonts_out = "\
name                                 type              encoding         emb sub uni object ID\n\
------------------------------------ ----------------- ---------------- --- --- --- ---------\n\
ABCDEF+CMR10                         Type 1            Builtin          yes yes no       4  0\n\
Helvetica                            Type 1            Standard         no  no  no       7  0\n";
        let font_rows = fonts_rows(Some(pdffonts_out));
        assert_eq!(font_rows.len(), 1);
        assert_eq!(font_rows[0]["severity"], "error");
        assert!(font_rows[0]["message"]
            .as_str()
            .unwrap()
            .contains("Helvetica"));
        assert_eq!(fonts_rows(None)[0]["code"], "fonts_check_failed");

        let pdfimages_out = "\
page   num  type   width height color comp bpc  enc interp  object ID x-ppi y-ppi size ratio\n\
   1     0  image    400    300  rgb     3   8  dct no            9  0    96    96  12K  3.4%\n\
   2     1  image    800    600  rgb     3   8  dct no           10  0   150   150  48K  3.4%\n\
   3     2  image   1600   1200  rgb     3   8  dct no           11  0   300   300  96K  3.4%\n";
        let img_rows = image_dpi_rows(Some(pdfimages_out));
        assert_eq!(img_rows.len(), 2);
        assert_eq!(img_rows[0]["severity"], "error");
        assert!(img_rows[0]["message"].as_str().unwrap().contains("96 DPI"));
        assert_eq!(img_rows[1]["severity"], "warning");
        assert!(img_rows[1]["message"].as_str().unwrap().contains("150 DPI"));

        let report = format_quality_report(&diags[..1], &font_rows);
        assert!(report.contains("Helvetica"));
    }

    #[test]
    fn synctex_forward_inverse_and_geometry_mapping_roundtrip() {
        // 1 bp = 65781.76 sp roughly; use 6578176 sp (~100 bp) for clean coordinates.
        let synctex = "\
SyncTeX Version:1\n\
Input:1:./main.tex\n\
Input:2:@toolchain/latex.ltx\n\
{1\n\
h1,10:6578176,13156352:13156352,657818,0\n\
h1,25:6578176,26312704:13156352,657818,0\n\
h2,5:6578176,26312704:13156352,657818,0\n\
}\n";
        let fwd = synctex_locate(synctex, "b-1", "main.tex", 11);
        assert_eq!(fwd["page"], 1);
        assert_eq!(fwd["rects"].as_array().unwrap().len(), 1);
        let rect = &fwd["rects"][0];
        let h = rect["h"].as_f64().unwrap();
        let v = rect["v"].as_f64().unwrap() + rect["height"].as_f64().unwrap() * 0.5;

        // Inverse lookup at those coordinates resolves back to `main.tex` line 10 (never `@toolchain/`).
        let inv = synctex_inverse(synctex, "b-1", 1, h + 1.0, v);
        assert_eq!(inv["file"], "./main.tex");
        assert_eq!(inv["line"], 10);

        // Missing file in forward lookup returns null page & empty rects.
        let missing = synctex_locate(synctex, "b-1", "other.tex", 1);
        assert!(missing["page"].is_null());
        assert!(missing["rects"].as_array().unwrap().is_empty());

        let sections = iter_section_headings("\\section{Intro}\nBody\n\\subsection*{Details}\n");
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0], (1, "section".into(), "Intro".into()));
        assert_eq!(sections[1], (3, "subsection".into(), "Details".into()));

        assert!(has_pdf_cross_reference(
            b"%PDF-1.4\nxref\n0 1\n0000000000 65535 f \ntrailer\n<< /Root 1 0 R >>\nstartxref\n9\n%%EOF\n"
        ));
        assert!(!has_pdf_cross_reference(b"%PDF-1.4\nxref\n0 1\n%%EOF"));
        assert!(!has_pdf_cross_reference(b"plain text without xref"));
    }

    #[test]
    fn validate_source_records_enforces_path_confinement_and_main_presence() {
        for bad_path in [
            "../escape.tex",
            "/abs/main.tex",
            "a\\b.tex",
            "a:b.tex",
            "a\0b.tex",
        ] {
            let err =
                validate_source_records(&[json!({"path": bad_path, "content": "hi"})], bad_path)
                    .unwrap_err();
            assert_eq!(
                err.code.as_deref(),
                Some("source_path"),
                "path={bad_path:?}"
            );
        }
        let empty = validate_source_records(&[], "main.tex").unwrap_err();
        assert_eq!(empty.code.as_deref(), Some("source_limit"));

        let missing_main =
            validate_source_records(&[json!({"path": "sec.tex", "content": "x"})], "main.tex")
                .unwrap_err();
        assert_eq!(missing_main.code.as_deref(), Some("main_file"));

        let ok = validate_source_records(
            &[
                json!({"path": "sections/b.tex", "content": "B"}),
                json!({"path": "main.tex", "content": "M"}),
            ],
            "main.tex",
        )
        .unwrap();
        assert_eq!(ok["files"][0][0], "main.tex");
        assert_eq!(ok["files"][1][0], "sections/b.tex");
        assert_eq!(ok["manifest_digest"].as_str().unwrap().len(), 64);

        let merged = merge_and_cap_check_rows(&json!({
            "row_groups": [
                [{"severity": "info", "file": "b.tex", "line": 2}],
                [{"severity": "error", "file": "a.tex", "line": 5}, {"severity": "warning", "file": "a.tex", "line": 1}]
            ],
            "max_rows": 2,
            "sort": true,
        }))
        .unwrap();
        let arr = merged.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["severity"], "error");
        assert_eq!(arr[1]["severity"], "warning");
    }
}
