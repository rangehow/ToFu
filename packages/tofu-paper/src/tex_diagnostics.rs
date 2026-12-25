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
pub(crate) const MAX_ROWS_PER_RULE: usize = 16;
const DPI_WARNING: i64 = 200;
const DPI_ERROR: i64 = 120;

pub(crate) fn strip_tex_comments(raw: &str) -> String {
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

pub(crate) fn line_at(text: &str, byte_pos: usize) -> i64 {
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

fn is_escaped_by_backslash(bytes: &[u8], pos: usize) -> bool {
    let mut backslashes = 0usize;
    let mut k = pos;
    while k > 0 && bytes[k - 1] == b'\\' {
        backslashes += 1;
        k -= 1;
    }
    backslashes % 2 == 1
}

pub fn balanced_braces(text: &str, open_byte_pos: usize) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut depth: i32 = 0;
    let mut pos = open_byte_pos;
    while pos < bytes.len() {
        let b = bytes[pos];
        let escaped = is_escaped_by_backslash(bytes, pos);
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

pub(crate) struct FloatBlock<'a> {
    pub(crate) env: &'a str,
    pub(crate) full_start: usize,
    pub(crate) full_end: usize,
    body_start: usize,
    pub(crate) body: &'a str,
}

pub(crate) fn find_float_blocks(text: &str) -> Vec<FloatBlock<'_>> {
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

pub(crate) fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^{}\s]+)\}").expect("static regex"))
}

/// Table fragments may inherit their label from a surrounding table or table*.
/// Inspect only supplied sources and require every such use to be labelled.
pub(crate) fn labelled_table_inputs<'a>(
    sources: impl IntoIterator<Item = &'a str>,
) -> HashSet<String> {
    let mut inputs = HashMap::new();
    let Some(input) = layout_input_arg_re() else {
        return HashSet::new();
    };
    for source in sources {
        let tex = strip_tex_comments(source);
        for block in find_float_blocks(&tex) {
            if !matches!(block.env, "table" | "table*") {
                continue;
            }
            let labelled = label_re().is_match(block.body);
            for cap in input.captures_iter(block.body) {
                let path = cap[1].trim();
                let path = path.strip_prefix("./").unwrap_or(path);
                let Some(file) = path.strip_prefix("tables/") else {
                    continue;
                };
                let name = file.strip_suffix(".tex").unwrap_or(file);
                inputs
                    .entry(format!("{name}.tex"))
                    .and_modify(|ok| *ok &= labelled)
                    .or_insert(labelled);
            }
        }
    }
    inputs
        .into_iter()
        .filter_map(|(file, ok)| ok.then_some(file))
        .collect()
}

pub(crate) fn has_tex_label(tex: &str) -> bool {
    label_re().is_match(&strip_tex_comments(tex))
}

/// Offset of the command and each label it names. Only cleveref takes a list.
pub(crate) fn reference_targets(tex: &str) -> impl Iterator<Item = (usize, &str)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\\(ref|eqref|pageref|autoref|cref|Cref|vref|vpageref|namecref|nameref)\*?\s*(?:\[[^\[\]]*\]\s*)?\{([^{}]+)\}")
            .expect("static regex")
    });
    re.captures_iter(tex).flat_map(|cap| {
        let offset = cap.get_match().start();
        let (_, [command, keys]) = cap.extract();
        let list = matches!(command, "cref" | "Cref");
        keys.split(move |ch| list && ch == ',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(move |key| (offset, key))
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

/// Empirical & LaTeX-kernel bounds for deterministic manuscript layout QA
/// (all grounded in `docs/CCFA_CORPUS_ANALYSIS.md`, `document_engine.rs`, or LaTeX2e):
/// - 30 CCF-A Best/Outstanding/Oral papers: median 8 body figures, IQR 5–9.
const CCFA_BODY_FIGURES_IQR_LOW: usize = 5;
/// - 4-page short-paper body depth baseline (`4 * 320` words, matching `writing_craft::audit_manuscript_depth`).
const CCFA_SHORT_PAPER_MIN_BODY_WORDS: usize = 1_280;
/// - Appendix figure dump ratio when main-body figures remain below `CCFA_BODY_FIGURES_IQR_LOW`.
const APPENDIX_FIGURE_DUMP_RATIO: usize = 3;
/// - Complement of `document_engine::booktabs_table_quality_audit`'s `>= 5` wide-table column count.
const WIDE_TABLE_MIN_COLS: usize = 5;
/// - 127 CCF-A papers median sentence length (24.8 words); max bridge between consecutive narrow tables.
const CCFA_MEDIAN_SENTENCE_WORDS: usize = 25;
/// - LaTeX2e kernel default `\floatpagefraction` (`0.5`).
const LATEX_KERNEL_FLOATPAGEFRACTION: f64 = 0.5;
/// - LaTeX2e kernel default `\dbltopfraction` (`0.7`); a `figure*[t]` without `[p]`
///   exceeding this stalls the entire double-column float queue until `\clearpage`/EOF.
const LATEX_KERNEL_DBLTOPFRACTION: f64 = 0.7;
/// - Minimal caption + `\dbltextfloatsep` reserve as a fraction of `\textheight`
///   (~3-line caption 33pt + 20pt sep ≈ 53pt / 648pt ≈ 0.08).
const FLOAT_CAPTION_RESERVE_FRACTION: f64 = 0.08;
/// - A centered table strictly narrower than half of `\textwidth` fits in one column / `minipage` pair.
const HALF_COLUMN_WIDTH_FRACTION: f64 = 0.5;
/// - Strictly wider than one column in a two-column layout (half text width plus gutter).
const SINGLE_COLUMN_MAX_WIDTH_FRACTION: f64 = 0.55;

fn opt_regex(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

fn layout_documentclass_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"\\documentclass\s*(?:\[([^\]]*)\])?\s*\{([^{}]*)\}"))
        .as_ref()
}

fn layout_usepackage_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"\\usepackage\s*(?:\[[^\]]*\])?\s*\{([^{}]*)\}"))
        .as_ref()
}

pub(crate) fn layout_token_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(concat!(
            r"\\appendix\b|",
            r"\\begin\s*\{appendix\}|",
            r"\\label\s*\{tofu-pipeline-body-end\}|",
            r"\\onecolumn\b|",
            r"\\twocolumn\b|",
            r"\\begin\s*\{document\}|",
            r"\\(?:input|include|subfile)\s*\{([^{}]+)\}|",
            r"\\begin\s*\{(figure\*?|table\*?|longtable\*?)\}"
        ))
    })
    .as_ref()
}

fn layout_figure_content_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(r"\\includegraphics\*?\s*(?:\[[^\]]{0,400}\])?\s*\{|\\begin\s*\{tikzpicture\}")
    })
    .as_ref()
}

fn layout_input_arg_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"\\(?:input|include|subfile)\s*\{([^{}]+)\}"))
        .as_ref()
}

fn layout_tabular_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(r"\\begin\s*\{(tabular\*|tabularx|tabulary|tabular|longtable\*?)\}")
    })
    .as_ref()
}

fn layout_side_by_side_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"\\begin\s*\{(?:minipage|subtable)\}|\\parbox\b"))
        .as_ref()
}

fn layout_full_width_span_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(concat!(
            r"\\resizebox\*?\s*\{[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}|",
            r"\\begin\s*\{(?:tabularx|tabular\*|tabulary)\}\s*\{[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}|",
            r"\\extracolsep\s*\{\s*\\fill\s*\}|",
            r"\\begin\s*\{adjustbox\}\s*\{[^{}]*(?:^|[^a-zA-Z])width\s*=[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}"
        ))
    })
    .as_ref()
}

fn layout_bridge_strip_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(r"\\(?:FloatBarrier|clearpage|cleardoublepage|newpage|medskip|smallskip|bigskip|noindent|par)\b|\\(?:vspace|hspace)\*?\s*\{[^{}]*\}")
    })
    .as_ref()
}

fn layout_section_break_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        opt_regex(r"\\(?:section|subsection|subsubsection|chapter|appendix|bibliography|printbibliography)\b|\\begin\s*\{(?:figure\*?|appendix)\}")
    })
    .as_ref()
}

fn layout_cmd_strip_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"\\[A-Za-z@]+\*?(?:\[[^\]]*\])?"))
        .as_ref()
}

fn normalize_tex_lookup_key(path: &str) -> String {
    let clean = path.trim().trim_matches('"').replace('\\', "/");
    let stripped = clean.strip_prefix("./").unwrap_or(&clean);
    stripped.to_ascii_lowercase()
}

pub(crate) fn is_standalone_tex_source(stripped: &str) -> bool {
    layout_documentclass_re()
        .and_then(|re| re.captures(stripped))
        .and_then(|c| c.get(2))
        .is_some_and(|m| {
            matches!(
                m.as_str().trim().to_ascii_lowercase().as_str(),
                "standalone" | "preview" | "tikzposter"
            )
        })
}

fn is_two_column_document(stripped: &str) -> bool {
    if let Some(re) = layout_documentclass_re() {
        if let Some(cap) = re.captures(stripped) {
            let opts = cap
                .get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            let cls = cap
                .get(2)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            if opts.contains("twocolumn") || opts.contains("sigconf") || cls.contains("ieeetran") {
                return true;
            }
        }
    }
    if let Some(re) = layout_usepackage_re() {
        for cap in re.captures_iter(stripped) {
            let pkgs = cap[1].to_ascii_lowercase();
            if pkgs.split(',').any(|p| {
                let t = p.trim();
                t.starts_with("icml")
                    || t == "acl"
                    || t.starts_with("acl")
                    || t.starts_with("emnlp")
                    || t.starts_with("naacl")
                    || t.starts_with("eacl")
                    || t.starts_with("cvpr")
                    || t.starts_with("iccv")
                    || t.starts_with("eccv")
                    || t.starts_with("aaai")
                    || t.starts_with("ijcai")
            }) {
                return true;
            }
        }
    }
    stripped.contains("\\twocolumn")
}

fn count_plain_words(stripped_latex: &str) -> usize {
    let no_cmds = if let Some(re) = layout_cmd_strip_re() {
        re.replace_all(stripped_latex, " ")
    } else {
        std::borrow::Cow::Borrowed(stripped_latex)
    };
    no_cmds
        .split_whitespace()
        .filter(|tok| tok.chars().any(|c| c.is_ascii_alphanumeric()))
        .count()
}

fn parse_tabular_column_spec(spec: &str, depth: usize) -> (usize, usize, bool) {
    if depth > 4 {
        return (0, 0, false);
    }
    let bytes = spec.as_bytes();
    let mut pos = 0usize;
    let mut narrow = 0usize;
    let mut wide = 0usize;
    let mut has_fill = false;
    while pos < bytes.len() {
        let ch = bytes[pos] as char;
        match ch {
            '@' | '!' | '>' | '<' => {
                if let Some((arg, _, end)) = brace_argument(spec, pos + 1) {
                    if arg.contains("\\extracolsep") && arg.contains("\\fill") {
                        has_fill = true;
                    }
                    pos = end;
                } else {
                    pos += 1;
                }
            }
            '*' => {
                if let Some((count_str, _, after_cnt)) = brace_argument(spec, pos + 1) {
                    if let Some((inner, _, after_inner)) = brace_argument(spec, after_cnt) {
                        let repeat = count_str.trim().parse::<usize>().unwrap_or(1).min(64);
                        let (dn, dw, df) = parse_tabular_column_spec(&inner, depth + 1);
                        narrow += dn * repeat;
                        wide += dw * repeat;
                        has_fill |= df;
                        pos = after_inner;
                        continue;
                    }
                }
                pos += 1;
            }
            'p' | 'm' | 'b' | 'D' => {
                wide += usize::from(matches!(ch, 'p' | 'm' | 'b'));
                narrow += usize::from(ch == 'D');
                if let Some((_, _, end)) = brace_argument(spec, pos + 1) {
                    pos = end;
                    if ch == 'D' {
                        for _ in 0..2 {
                            if let Some((_, _, e2)) = brace_argument(spec, pos) {
                                pos = e2;
                            }
                        }
                    }
                } else {
                    pos += 1;
                }
            }
            'w' | 'W' => {
                wide += 1;
                pos += 1;
                for _ in 0..2 {
                    if let Some((_, _, end)) = brace_argument(spec, pos) {
                        pos = end;
                    }
                }
            }
            'X' | 'Y' | 'L' | 'C' | 'R' => {
                wide += 1;
                pos += 1;
            }
            'l' | 'c' | 'r' | 'S' | 's' | 'd' => {
                narrow += 1;
                pos = skip_optional(spec, pos + 1);
            }
            _ => {
                pos += 1;
            }
        }
    }
    (narrow, wide, has_fill)
}

struct TableSpecSummary {
    narrow_cols: usize,
    wide_cols: usize,
    spans_full_width: bool,
    has_side_by_side: bool,
    has_tabular: bool,
}

fn inspect_table_body(body: &str) -> TableSpecSummary {
    let mut narrow_cols = 0usize;
    let mut wide_cols = 0usize;
    let mut spans_full_width = layout_full_width_span_re().is_some_and(|re| re.is_match(body));
    let mut tabular_count = 0usize;
    if let Some(re) = layout_tabular_re() {
        for cap in re.captures_iter(body) {
            tabular_count += 1;
            let env = &cap[1];
            let mut pos = cap.get_match().end();
            if matches!(env, "tabular*" | "tabularx" | "tabulary") {
                let Some((w, _, w_end)) = brace_argument(body, pos) else {
                    continue;
                };
                if w.contains("\\textwidth") || w.contains("\\linewidth") {
                    spans_full_width = true;
                }
                pos = w_end;
            }
            if let Some((spec, _, _)) = brace_argument(body, pos) {
                let (n, w, fill) = parse_tabular_column_spec(&spec, 0);
                narrow_cols += n;
                wide_cols += w;
                spans_full_width |= fill;
            }
        }
    }
    let container_count = layout_side_by_side_re().map_or(0, |re| re.find_iter(body).count());
    TableSpecSummary {
        narrow_cols,
        wide_cols,
        spans_full_width,
        has_side_by_side: container_count >= 2 || tabular_count >= 2,
        has_tabular: tabular_count > 0,
    }
}

fn resolve_doc_index(
    lookup: &HashMap<String, usize>,
    cur_path: &str,
    main_dir: &str,
    raw_ref: &str,
) -> Option<usize> {
    let clean = normalize_tex_lookup_key(raw_ref);
    if clean.is_empty() {
        return None;
    }
    let cur_dir = cur_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let with_tex = if clean.ends_with(".tex") || clean.ends_with(".ltx") {
        clean.clone()
    } else {
        format!("{clean}.tex")
    };
    let mut cands = Vec::new();
    for base in [cur_dir, main_dir, ""] {
        if base.is_empty() {
            cands.push(with_tex.clone());
            cands.push(clean.clone());
        } else {
            let b = normalize_tex_lookup_key(base);
            cands.push(format!("{b}/{with_tex}"));
            cands.push(format!("{b}/{clean}"));
        }
    }
    for cand in cands {
        if let Some(&idx) = lookup.get(&cand) {
            return Some(idx);
        }
    }
    None
}

pub(crate) fn path_looks_appendix(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.split('/').any(|seg| {
        seg.contains("appendix")
            || seg.starts_with("app_")
            || seg.starts_with("app-")
            || seg == "supp"
            || seg == "supplementary"
            || seg.starts_with("supp_")
    })
}

fn is_narrow_unexpanded_table(summary: &TableSpecSummary) -> bool {
    summary.has_tabular
        && summary.narrow_cols > 0
        && summary.narrow_cols < WIDE_TABLE_MIN_COLS
        && summary.wide_cols == 0
        && !summary.spans_full_width
        && !summary.has_side_by_side
}

struct RecordedTable {
    file: String,
    line: i64,
    label: Option<String>,
    env: String,
    is_narrow: bool,
    is_full_width: bool,
    in_explicit_onecolumn: bool,
    narrow_cols: usize,
    bridge_before_words: usize,
    bridge_before_has_break: bool,
}

/// Deterministic human-readability & LaTeX layout source checks:
/// - `main_body_zero_figures` (`error`): 0 figures in main body when appendix has figures or body >= 4-page baseline.
/// - `appendix_figure_dump` (`warning`): main body below CCF-A IQR lower bound (5) while appendix holds >= 3x as many figures.
/// - `skinny_table_layout` (`warning`): full-width `table*` (or `\onecolumn` `table` in a two-column doc) with <= 4 narrow columns.
/// - `consecutive_skinny_tables` (`warning`): adjacent narrow tables separated only by whitespace or a single-sentence bridge.
pub fn layout_quality_rows(tex_files: &[(String, String)]) -> Vec<Value> {
    if tex_files.is_empty() {
        return Vec::new();
    }
    let docs: Vec<(String, String, bool)> = tex_files
        .iter()
        .map(|(path, raw)| {
            let stripped = strip_tex_comments(raw);
            let standalone = is_standalone_tex_source(&stripped);
            (path.clone(), stripped, standalone)
        })
        .collect();

    let mut lookup: HashMap<String, usize> = HashMap::new();
    for (idx, (path, _, standalone)) in docs.iter().enumerate() {
        if !standalone {
            lookup.entry(normalize_tex_lookup_key(path)).or_insert(idx);
        }
    }

    let main_idx = docs
        .iter()
        .enumerate()
        .filter(|(_, (_, stripped, standalone))| {
            !standalone && layout_documentclass_re().is_some_and(|re| re.is_match(stripped))
        })
        .min_by_key(|(idx, (path, _, _))| {
            let base = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
            let name_rank = match base.as_str() {
                "main.tex" => 0u8,
                "paper.tex" | "manuscript.tex" => 1u8,
                _ => 2u8,
            };
            (name_rank, path.matches('/').count(), *idx)
        })
        .map(|(idx, _)| idx);

    struct WalkState<'a> {
        docs: &'a [(String, String, bool)],
        lookup: &'a HashMap<String, usize>,
        main_dir: String,
        visited: HashSet<usize>,
        two_column_doc: bool,
        in_document: bool,
        has_begin_document: bool,
        in_appendix: bool,
        in_explicit_onecolumn: bool,
        main_body_figures: usize,
        appendix_figures: usize,
        body_words: usize,
        tables: Vec<RecordedTable>,
        pending_bridge: String,
        pending_bridge_has_break: bool,
    }

    fn push_bridge_text(state: &mut WalkState<'_>, slice: &str) {
        if slice.is_empty() {
            return;
        }
        if layout_section_break_re().is_some_and(|re| re.is_match(slice)) {
            state.pending_bridge_has_break = true;
        }
        let cleaned = if let Some(re) = layout_bridge_strip_re() {
            re.replace_all(slice, " ")
        } else {
            std::borrow::Cow::Borrowed(slice)
        };
        if !state.pending_bridge_has_break {
            state.pending_bridge.push(' ');
            state.pending_bridge.push_str(&cleaned);
        }
        if (!state.has_begin_document || state.in_document) && !state.in_appendix {
            state.body_words += count_plain_words(slice);
        }
    }

    fn count_inline_figures(slice: &str) -> usize {
        layout_figure_content_re().map_or(0, |re| re.find_iter(slice).count())
    }

    fn walk_doc(state: &mut WalkState<'_>, doc_idx: usize) {
        if !state.visited.insert(doc_idx) {
            return;
        }
        let (ref path, ref text, standalone) = state.docs[doc_idx];
        if standalone {
            return;
        }
        let Some(tok_re) = layout_token_re() else {
            return;
        };
        let mut cursor = 0usize;
        while cursor < text.len() {
            let Some(caps) = tok_re.captures(&text[cursor..]) else {
                let tail = &text[cursor..];
                let inline_figs = count_inline_figures(tail);
                if state.in_appendix {
                    state.appendix_figures += inline_figs;
                } else {
                    state.main_body_figures += inline_figs;
                }
                push_bridge_text(state, tail);
                break;
            };
            let full = caps.get_match();
            let abs_start = cursor + full.start();
            let abs_end = cursor + full.end();
            let between = &text[cursor..abs_start];
            let inline_figs = count_inline_figures(between);
            if state.in_appendix {
                state.appendix_figures += inline_figs;
            } else {
                state.main_body_figures += inline_figs;
            }
            push_bridge_text(state, between);

            let matched = full.as_str();
            if matched.starts_with("\\appendix")
                || matched.contains("{appendix}")
                || matched.contains("tofu-pipeline-body-end")
            {
                state.in_appendix = true;
                state.pending_bridge_has_break = true;
                cursor = abs_end;
            } else if matched.starts_with("\\onecolumn") {
                state.in_explicit_onecolumn = true;
                cursor = abs_end;
            } else if matched.starts_with("\\twocolumn") {
                state.in_explicit_onecolumn = false;
                cursor = abs_end;
            } else if matched.contains("{document}") {
                state.in_document = true;
                cursor = abs_end;
            } else if let Some(input_m) = caps.get(1) {
                let raw_ref = input_m.as_str();
                if let Some(child_idx) =
                    resolve_doc_index(state.lookup, path, &state.main_dir, raw_ref)
                {
                    walk_doc(state, child_idx);
                } else {
                    let lower_ref = raw_ref.to_ascii_lowercase();
                    if lower_ref.contains("figures/") || lower_ref.contains("figs/") {
                        if state.in_appendix {
                            state.appendix_figures += 1;
                        } else {
                            state.main_body_figures += 1;
                        }
                        state.pending_bridge_has_break = true;
                    }
                }
                cursor = abs_end;
            } else if let Some(env_m) = caps.get(2) {
                let env = env_m.as_str();
                let end_tag = format!("\\end{{{env}}}");
                let Some(rel_end) = text[abs_end..].find(&end_tag) else {
                    cursor = abs_end;
                    continue;
                };
                let body_end = abs_end + rel_end;
                let body = &text[abs_end..body_end];
                let block_end = body_end + end_tag.len();
                let line = line_at(text, abs_start);

                if env.starts_with("figure") {
                    let mut expanded_figs = count_inline_figures(body);
                    let mut has_unresolved_input = false;
                    if let Some(in_re) = layout_input_arg_re() {
                        for ic in in_re.captures_iter(body) {
                            if let Some(child_idx) =
                                resolve_doc_index(state.lookup, path, &state.main_dir, &ic[1])
                            {
                                expanded_figs += count_inline_figures(&state.docs[child_idx].1);
                                state.visited.insert(child_idx);
                            } else {
                                has_unresolved_input = true;
                            }
                        }
                    }
                    let fig_count = if expanded_figs > 0 {
                        expanded_figs
                    } else if has_unresolved_input {
                        1
                    } else {
                        0
                    };
                    if state.in_appendix {
                        state.appendix_figures += fig_count;
                    } else {
                        state.main_body_figures += fig_count;
                    }
                    state.pending_bridge_has_break = true;
                } else {
                    let mut combined_body = if env.starts_with("longtable") {
                        text[abs_start..block_end].to_owned()
                    } else {
                        body.to_owned()
                    };
                    if let Some(in_re) = layout_input_arg_re() {
                        for ic in in_re.captures_iter(body) {
                            if let Some(child_idx) =
                                resolve_doc_index(state.lookup, path, &state.main_dir, &ic[1])
                            {
                                combined_body.push('\n');
                                combined_body.push_str(&state.docs[child_idx].1);
                            }
                        }
                    }
                    let summary = inspect_table_body(&combined_body);
                    let label = label_re()
                        .captures(&combined_body)
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().trim().to_owned());
                    let is_narrow = is_narrow_unexpanded_table(&summary);
                    let is_full_width =
                        env == "table*" || (state.two_column_doc && state.in_explicit_onecolumn);
                    let bridge_words = count_plain_words(&state.pending_bridge);
                    state.tables.push(RecordedTable {
                        file: path.clone(),
                        line,
                        label,
                        env: env.to_owned(),
                        is_narrow,
                        is_full_width,
                        in_explicit_onecolumn: state.in_explicit_onecolumn,
                        narrow_cols: summary.narrow_cols,
                        bridge_before_words: bridge_words,
                        bridge_before_has_break: state.pending_bridge_has_break,
                    });
                    state.pending_bridge.clear();
                    state.pending_bridge_has_break = false;
                }
                cursor = block_end;
            } else {
                cursor = abs_end;
            }
        }
    }

    let (main_file_label, two_column_doc, has_begin_document, main_dir) = if let Some(mi) = main_idx
    {
        let (ref p, ref s, _) = docs[mi];
        let dir = p.rsplit_once('/').map(|(d, _)| d).unwrap_or("").to_owned();
        (
            p.clone(),
            is_two_column_document(s),
            s.contains("\\begin{document}") || s.contains("\\begin {document}"),
            dir,
        )
    } else {
        (docs[0].0.clone(), false, false, String::new())
    };

    let mut state = WalkState {
        docs: &docs,
        lookup: &lookup,
        main_dir,
        visited: HashSet::new(),
        two_column_doc,
        in_document: !has_begin_document,
        has_begin_document,
        in_appendix: false,
        in_explicit_onecolumn: false,
        main_body_figures: 0,
        appendix_figures: 0,
        body_words: 0,
        tables: Vec::new(),
        pending_bridge: String::new(),
        pending_bridge_has_break: true,
    };

    if let Some(mi) = main_idx {
        walk_doc(&mut state, mi);
    } else {
        for (idx, (doc_path, _, _)) in docs.iter().enumerate() {
            state.in_appendix = path_looks_appendix(doc_path);
            state.pending_bridge.clear();
            state.pending_bridge_has_break = true;
            walk_doc(&mut state, idx);
        }
    }

    let mut rows: Vec<Value> = Vec::new();

    if state.main_body_figures == 0
        && (state.appendix_figures > 0 || state.body_words >= CCFA_SHORT_PAPER_MIN_BODY_WORDS)
    {
        let detail = if state.appendix_figures > 0 {
            format!(
                "Main body has 0 figures while the appendix contains {} figure(s)",
                state.appendix_figures
            )
        } else {
            format!(
                "Main body has 0 figures across ~{} body words (4-page CCF-A baseline: {}; Best Paper median: 8)",
                state.body_words, CCFA_SHORT_PAPER_MIN_BODY_WORDS
            )
        };
        rows.push(check_row(
            "error",
            "main_body_zero_figures",
            &format!(
                "{detail}; promote a flagship overview, method, or headline result figure into the main body so human reviewers can grasp the core claim visually"
            ),
            &main_file_label,
            Some(1),
        ));
    } else if state.main_body_figures > 0
        && state.main_body_figures < CCFA_BODY_FIGURES_IQR_LOW
        && state.appendix_figures >= APPENDIX_FIGURE_DUMP_RATIO * state.main_body_figures
    {
        rows.push(check_row(
            "warning",
            "appendix_figure_dump",
            &format!(
                "Main body contains only {} figure(s) (below CCF-A Best Paper IQR 5–9) while the appendix holds {} (>= {}x main body); promote key visual results from the appendix into the main narrative",
                state.main_body_figures, state.appendix_figures, APPENDIX_FIGURE_DUMP_RATIO
            ),
            &main_file_label,
            Some(1),
        ));
    }

    let mut skinny_rows = Vec::new();
    for tbl in &state.tables {
        if tbl.is_full_width && tbl.is_narrow {
            let tag = tbl
                .label
                .as_deref()
                .map(|l| format!(" (\\label{{{l}}})"))
                .unwrap_or_default();
            let advice = if tbl.env == "table*" {
                "convert to single-column \\begin{table}, pair two narrow tables side-by-side inside minipages, or stretch with tabularx/tabular* + \\extracolsep{\\fill}"
            } else if tbl.in_explicit_onecolumn {
                "pair two narrow tables side-by-side inside minipages, widen with tabularx/tabular* + \\extracolsep{\\fill}, or keep a two-column appendix layout"
            } else {
                "pair with an adjacent narrow table in minipages or widen with tabularx/tabular*"
            };
            skinny_rows.push(check_row(
                "warning",
                "skinny_table_layout",
                &format!(
                    "Full-width \\begin{{{}}}{tag} has only {} narrow column(s) with no wide (p/m/b/X) column or width span, leaving excessive blank margins; {advice}",
                    tbl.env, tbl.narrow_cols
                ),
                &tbl.file,
                Some(tbl.line),
            ));
        }
    }
    rows.extend(skinny_rows.into_iter().take(MAX_ROWS_PER_RULE));

    let mut consec_rows = Vec::new();
    let mut i = 1usize;
    while i < state.tables.len() {
        let prev = &state.tables[i - 1];
        let curr = &state.tables[i];
        if prev.is_narrow
            && curr.is_narrow
            && !curr.bridge_before_has_break
            && curr.bridge_before_words <= CCFA_MEDIAN_SENTENCE_WORDS
        {
            let prev_tag = prev.label.as_deref().unwrap_or(&prev.env);
            let curr_tag = curr.label.as_deref().unwrap_or(&curr.env);
            consec_rows.push(check_row(
                "warning",
                "consecutive_skinny_tables",
                &format!(
                    "Consecutive narrow tables '{prev_tag}' ({} cols) and '{curr_tag}' ({} cols) are separated by only {} prose word(s); pair them side-by-side inside one table* using minipages or merge them into one unified comparison table",
                    prev.narrow_cols, curr.narrow_cols, curr.bridge_before_words
                ),
                &curr.file,
                Some(curr.line),
            ));
            i += 2;
            continue;
        }
        i += 1;
    }
    rows.extend(consec_rows.into_iter().take(MAX_ROWS_PER_RULE));

    // Check explicit `height=`/`totalheight=` inside `figure*[t]` (without `p`) against `\dbltopfraction`.
    rows.extend(check_explicit_wide_figure_heights(&docs));

    rows
}

fn parse_active_dbltopfraction(stripped: &str) -> f64 {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            opt_regex(r"\\renewcommand\s*\{\s*\\dbltopfraction\s*\}\s*\{\s*([0-9.]+)\s*\}")
        })
        .as_ref()
    else {
        return LATEX_KERNEL_DBLTOPFRACTION;
    };
    let mut val = LATEX_KERNEL_DBLTOPFRACTION;
    for cap in re.captures_iter(stripped) {
        if let Ok(parsed) = cap[1].parse::<f64>() {
            if parsed.is_finite() && parsed > 0.0 && parsed <= 1.0 {
                val = parsed;
            }
        }
    }
    val
}

fn figure_placement_lacks_p(body: &str) -> bool {
    let trimmed = body.trim_start();
    let Some(after_open) = trimmed.strip_prefix('[') else {
        // Omitted optional specifier defaults to `[tbp]` in LaTeX `article`, which includes `p`.
        return false;
    };
    let Some(close) = after_open.find(']') else {
        return false;
    };
    let spec = after_open[..close].trim();
    !spec.is_empty() && !spec.contains('p')
}

fn parse_max_height_textheight_cap(opts_or_body: &str) -> Option<f64> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| opt_regex(r"max\s+(?:total)?height\s*=\s*([0-9.]+)\s*\\textheight"))
        .as_ref()?;
    re.captures_iter(opts_or_body)
        .filter_map(|c| c[1].parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .reduce(f64::min)
}

fn parse_explicit_textheight_factor(opts: &str) -> Option<f64> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| opt_regex(r"(?:^|[,\s{\[])(?:total)?height\s*=\s*([0-9.]*)\s*\\textheight"))
        .as_ref()?;
    for cap in re.captures_iter(opts) {
        let start = cap.get_match().start();
        let before = opts[..start].trim_end();
        if before.ends_with("max") {
            continue;
        }
        let raw = cap[1].trim();
        let v = if raw.is_empty() {
            1.0
        } else {
            let Ok(parsed) = raw.parse::<f64>() else {
                continue;
            };
            parsed
        };
        if v.is_finite() && v > 0.0 {
            return Some(v);
        }
    }
    None
}

fn parse_width_text_factor(opts: &str) -> f64 {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            opt_regex(
                r"(?:^|[,\s{])(?:max\s+)?width\s*=\s*([0-9.]*)\s*\\(?:textwidth|linewidth|hsize)",
            )
        })
        .as_ref()
    else {
        return 1.0;
    };
    for cap in re.captures_iter(opts) {
        let raw = cap[1].trim();
        if raw.is_empty() {
            return 1.0;
        }
        if let Ok(v) = raw.parse::<f64>() {
            if v.is_finite() && v > 0.0 {
                return v.min(1.0);
            }
        }
    }
    1.0
}

fn check_explicit_wide_figure_heights(docs: &[(String, String, bool)]) -> Vec<Value> {
    let mut dbltop = LATEX_KERNEL_DBLTOPFRACTION;
    for (_, stripped, standalone) in docs {
        if !standalone {
            let v = parse_active_dbltopfraction(stripped);
            if (v - LATEX_KERNEL_DBLTOPFRACTION).abs() > 1e-6 {
                dbltop = v;
            }
        }
    }
    let safe_limit = (dbltop - FLOAT_CAPTION_RESERVE_FRACTION).max(0.1);
    let mut rows = Vec::new();
    for (path, stripped, standalone) in docs {
        if *standalone {
            continue;
        }
        for b in find_float_blocks(stripped) {
            if b.env != "figure*" || !figure_placement_lacks_p(b.body) {
                continue;
            }
            if let Some(cap) = parse_max_height_textheight_cap(b.body) {
                if cap <= safe_limit {
                    continue;
                }
            }
            if let Some(h) = parse_explicit_textheight_factor(b.body) {
                if h > safe_limit {
                    rows.push(check_row(
                        "error",
                        "oversized_double_column_float",
                        &format!(
                            "\\begin{{figure*}} without [p] specifies height={h:.2}\\textheight, exceeding \\dbltopfraction ({dbltop:.2}) minus caption reserve (~{safe_limit:.2}); an oversized figure*[t] stalls the entire double-column float queue and dumps subsequent figures past References. Cap height/max totalheight <= {safe_limit:.2}\\textheight, include [p], or raise \\dbltopfraction to 0.9"
                        ),
                        path,
                        Some(line_at(stripped, b.full_start)),
                    ));
                }
            }
        }
    }
    rows.truncate(MAX_ROWS_PER_RULE);
    rows
}

fn read_pdf_mediabox_pt(pdf_path: &Path) -> Option<(f64, f64)> {
    use std::io::{Read, Seek, SeekFrom};
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| {
            opt_regex(r"/MediaBox\s*\[\s*([-0-9.]+)\s+([-0-9.]+)\s+([-0-9.]+)\s+([-0-9.]+)\s*\]")
        })
        .as_ref()?;
    let mut file = crate::build_runner::open_regular_nofollow(pdf_path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let slice_len = 16 * 1024usize;
    let mut head = Vec::with_capacity(
        usize::try_from(file_len)
            .unwrap_or(slice_len)
            .min(slice_len),
    );
    (&mut file)
        .take(slice_len as u64)
        .read_to_end(&mut head)
        .ok()?;
    let scan = |buf: &[u8]| -> Option<(f64, f64)> {
        let txt = String::from_utf8_lossy(buf);
        let cap = re.captures(&txt)?;
        let x0: f64 = cap[1].parse().ok()?;
        let y0: f64 = cap[2].parse().ok()?;
        let x1: f64 = cap[3].parse().ok()?;
        let y1: f64 = cap[4].parse().ok()?;
        let w = (x1 - x0).abs();
        let h = (y1 - y0).abs();
        (w > 1.0 && h > 1.0).then_some((w, h))
    };
    if let Some(dim) = scan(&head) {
        return Some(dim);
    }
    if file_len > slice_len as u64 {
        file.seek(SeekFrom::Start(file_len.saturating_sub(slice_len as u64)))
            .ok()?;
        let mut tail = Vec::with_capacity(slice_len);
        file.take(slice_len as u64).read_to_end(&mut tail).ok()?;
        return scan(&tail);
    }
    None
}

/// Inspect resolved PDF figure `/MediaBox` aspect ratios inside `figure*[t]` blocks
/// lacking `[p]` to catch double-column floats whose rendered height + caption exceeds
/// `\dbltopfraction * \textheight` (stalling the entire LaTeX `figure*` queue).
/// Pure bounded file read (16 KiB head/tail per PDF); zero subprocesses.
pub fn check_wide_figure_pdf_heights(
    root: &Path,
    tex_files: &[(String, String)],
    graphics_dirs: &[PathBuf],
) -> Vec<Value> {
    static RE_INC: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re_inc) = RE_INC
        .get_or_init(|| {
            opt_regex(r"\\includegraphics\*?\s*(?:\[([^\]]{0,400})\])?\s*\{([^{}]{1,512})\}")
        })
        .as_ref()
    else {
        return Vec::new();
    };
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };

    let stripped_docs: Vec<(String, String)> = tex_files
        .iter()
        .filter_map(|(p, r)| {
            let s = strip_tex_comments(r);
            (!is_standalone_tex_source(&s)).then_some((p.clone(), s))
        })
        .collect();

    let mut dbltop = LATEX_KERNEL_DBLTOPFRACTION;
    let mut is_acl = false;
    let mut two_col = false;
    for (_, s) in &stripped_docs {
        let v = parse_active_dbltopfraction(s);
        if (v - LATEX_KERNEL_DBLTOPFRACTION).abs() > 1e-6 {
            dbltop = v;
        }
        if is_two_column_document(s) {
            two_col = true;
        }
        if layout_usepackage_re().is_some_and(|re| {
            re.captures_iter(s).any(|c| {
                c[1].to_ascii_lowercase().split(',').any(|p| {
                    let t = p.trim();
                    t == "acl"
                        || t.starts_with("acl")
                        || t.starts_with("emnlp")
                        || t.starts_with("naacl")
                        || t.starts_with("eacl")
                })
            })
        }) {
            is_acl = true;
        }
    }
    if !two_col {
        return Vec::new();
    }
    // Standard venue text blocks: ACL A4 (16.0 x 24.7 cm) vs ICML/letter (6.75 x 9.0 in).
    let (textwidth_pt, textheight_pt) = if is_acl {
        (453.54, 700.16)
    } else {
        (487.82, 648.0)
    };
    let safe_limit = (dbltop - FLOAT_CAPTION_RESERVE_FRACTION).max(0.1);
    let max_float_pt = dbltop * textheight_pt;
    let mut rows = Vec::new();

    for (path, s) in &stripped_docs {
        for b in find_float_blocks(s) {
            if b.env != "figure*" || !figure_placement_lacks_p(b.body) {
                continue;
            }
            if parse_max_height_textheight_cap(b.body).is_some_and(|cap| cap <= safe_limit) {
                continue;
            }
            // Skip multi-panel subfigures laid out inside side-by-side minipages/subfigures.
            if b.body.contains("\\begin{subfigure}")
                || layout_side_by_side_re().is_some_and(|re| re.find_iter(b.body).count() >= 2)
            {
                continue;
            }
            let caption_chars = caption_re()
                .find(b.body)
                .map(|m| balanced_braces(b.body, m.end() - 1).0.chars().count())
                .unwrap_or(0);
            let caption_lines = (caption_chars / 95).max(1) as f64;
            let overhead_pt = 28.0 + caption_lines * 11.0;

            for cap in re_inc.captures_iter(b.body) {
                let opts = cap.get(1).map_or("", |m| m.as_str());
                let target = cap[2].trim();
                if target.is_empty() || target.contains('\\') || target.contains("..") {
                    continue;
                }
                if parse_explicit_textheight_factor(opts).is_some() {
                    continue;
                }
                let pdf_name = if target.to_ascii_lowercase().ends_with(".pdf") {
                    target.to_owned()
                } else if Path::new(target).extension().is_none() {
                    format!("{target}.pdf")
                } else {
                    continue;
                };
                let resolved = graphics_dirs.iter().find_map(|d| {
                    let cand = d.join(&pdf_name);
                    let canon = std::fs::canonicalize(&cand).ok()?;
                    (canon.starts_with(&canon_root) && canon.is_file()).then_some(canon)
                });
                let Some(pdf_path) = resolved else {
                    continue;
                };
                let Some((w_nat, h_nat)) = read_pdf_mediabox_pt(&pdf_path) else {
                    continue;
                };
                let w_frac = parse_width_text_factor(opts);
                let rendered_h = w_frac * textwidth_pt * (h_nat / w_nat);
                let total_h = rendered_h + overhead_pt;
                if total_h > max_float_pt {
                    rows.push(check_row(
                        "error",
                        "oversized_double_column_float",
                        &format!(
                            "figure* without [p] includes '{target}' ({:.2}x{:.2} in) at width={w_frac:.2}\\textwidth -> ~{:.2} in tall with caption ({:.0}% of \\textheight), exceeding \\dbltopfraction={dbltop:.2} ({:.2} in); this stalls the entire figure* float queue and flushes subsequent figures past References. Shrink width/aspect ratio, wrap in adjustbox{{max width=\\linewidth,max totalheight={safe_limit:.2}\\textheight,keepaspectratio}}, add [p], or raise \\dbltopfraction to 0.9",
                            w_nat / 72.0,
                            h_nat / 72.0,
                            total_h / 72.0,
                            (total_h / textheight_pt) * 100.0,
                            max_float_pt / 72.0,
                        ),
                        path,
                        Some(line_at(s, b.full_start)),
                    ));
                }
            }
        }
    }
    rows.truncate(MAX_ROWS_PER_RULE);
    rows
}

fn pdf_caption_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"^(Figure|Fig\.|Table)\s+([A-Za-z]?\d+(?:\.\d+)?)\s*[.:]"))
        .as_ref()
}

fn pdf_appendix_head_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| opt_regex(r"^(?:Appendix\b|Appendices\b|A(?:\.1)?\.?\s+[A-Z])"))
        .as_ref()
}

struct PdfVisualLine {
    x_min: f64,
    y_min: f64,
    x_max: f64,
    y_max: f64,
    text: String,
    word_count: usize,
    alpha_word_count: usize,
}

fn detect_review_lineno_line_ids(words: &[crate::document_engine::PdfWordBox]) -> HashSet<usize> {
    let mut by_line: HashMap<usize, Vec<&crate::document_engine::PdfWordBox>> = HashMap::new();
    for w in words {
        by_line.entry(w.line_id).or_default().push(w);
    }
    // Single-word all-digit lines grouped by 4pt x_max bucket.
    let mut buckets: HashMap<i64, Vec<(i64, usize)>> = HashMap::new();
    for (lid, ws) in &by_line {
        if ws.len() == 1 {
            let w = ws[0];
            if w.width() <= 24.0
                && !w.text.is_empty()
                && w.text.len() <= 5
                && w.text.bytes().all(|b| b.is_ascii_digit())
            {
                if let Ok(num) = w.text.parse::<i64>() {
                    let bucket = (w.x_max / 4.0).round() as i64;
                    buckets.entry(bucket).or_default().push((num, *lid));
                }
            }
        }
    }
    let mut excluded = HashSet::new();
    for (_, mut items) in buckets {
        if items.len() < 10 {
            continue;
        }
        items.sort_by_key(|&(n, _)| n);
        let mut best_run = 1usize;
        let mut run = 1usize;
        for pair in items.windows(2) {
            if pair[1].0 == pair[0].0 + 1 {
                run += 1;
                best_run = best_run.max(run);
            } else if pair[1].0 != pair[0].0 {
                run = 1;
            }
        }
        if best_run >= 10 {
            for (_, lid) in items {
                excluded.insert(lid);
            }
        }
    }
    excluded
}

/// Deterministic compiled-PDF page-layout audit over Poppler `pdftotext -bbox-layout` XML.
/// Detects:
/// - `lonely_float_page` (`warning`): non-final float-only page holding 1 float occupying `< 50%`
///   (`LATEX_KERNEL_FLOATPAGEFRACTION`) of usable text height (with symmetric whitespace accounting
///   for textless raster figures via LaTeX's vertical centering `\@fptop`/`\@fpbot`).
/// - `skinny_rendered_table` (`warning`): full-width / one-column `Table N` whose centered body
///   spans `< 50%` of the page text width.
/// - `deferred_body_figures` (`error`): pages through References contain 0 rendered figures while
///   LaTeX deferred all figures onto post-reference pages before the appendix.
/// - `main_body_zero_figures` (`error`): pages through References contain 0 rendered figures while
///   all rendered figures appear strictly inside the appendix.
pub fn audit_pdf_layout_from_bbox_xml(xml: &str) -> Vec<Value> {
    let pages = crate::document_engine::parse_pdftotext_bbox_xml(xml);
    let total_pages = pages.len();
    if total_pages == 0 {
        return Vec::new();
    }

    struct PageSummary {
        page: usize,
        width_pt: f64,
        height_pt: f64,
        lines: Vec<PdfVisualLine>,
        words: Vec<crate::document_engine::PdfWordBox>,
        body_y_min: f64,
        body_y_max: f64,
        caption_spans: Vec<(String, bool, usize, usize)>, // (label, is_figure, start_line_idx, end_line_idx)
        has_references_heading: bool,
        has_appendix_heading: bool,
        wide_prose_lines: usize,
    }

    let mut summaries: Vec<PageSummary> = Vec::with_capacity(total_pages);
    let mut doc_y_mins: Vec<f64> = Vec::new();
    let mut doc_y_maxs: Vec<f64> = Vec::new();
    let mut doc_x_mins: Vec<f64> = Vec::new();
    let mut doc_x_maxs: Vec<f64> = Vec::new();

    for pg in &pages {
        if pg.height_pt <= 1.0 || pg.width_pt <= 1.0 {
            continue;
        }
        let lineno_lids = detect_review_lineno_line_ids(&pg.words);
        let mut by_line: std::collections::BTreeMap<
            usize,
            Vec<&crate::document_engine::PdfWordBox>,
        > = std::collections::BTreeMap::new();
        let mut kept_words = Vec::new();
        for w in &pg.words {
            if lineno_lids.contains(&w.line_id) {
                continue;
            }
            if w.y_max < pg.height_pt * 0.075 || w.y_min > pg.height_pt * 0.915 {
                continue;
            }
            by_line.entry(w.line_id).or_default().push(w);
            kept_words.push(w.clone());
        }

        let mut lines: Vec<PdfVisualLine> = Vec::with_capacity(by_line.len());
        let mut body_y_min = f64::INFINITY;
        let mut body_y_max = f64::NEG_INFINITY;
        let mut body_x_min = f64::INFINITY;
        let mut body_x_max = f64::NEG_INFINITY;

        for (_, mut ws) in by_line {
            ws.sort_by(|a, b| a.x_min.total_cmp(&b.x_min));
            let mut x_min = f64::INFINITY;
            let mut y_min = f64::INFINITY;
            let mut x_max = f64::NEG_INFINITY;
            let mut y_max = f64::NEG_INFINITY;
            let mut alpha_words = 0usize;
            let mut parts = Vec::with_capacity(ws.len());
            for w in &ws {
                x_min = x_min.min(w.x_min);
                y_min = y_min.min(w.y_min);
                x_max = x_max.max(w.x_max);
                y_max = y_max.max(w.y_max);
                if w.text.chars().any(|c| c.is_ascii_alphabetic()) {
                    alpha_words += 1;
                }
                parts.push(w.text.as_str());
            }
            let text = parts.join(" ");
            body_y_min = body_y_min.min(y_min);
            body_y_max = body_y_max.max(y_max);
            body_x_min = body_x_min.min(x_min);
            body_x_max = body_x_max.max(x_max);
            lines.push(PdfVisualLine {
                x_min,
                y_min,
                x_max,
                y_max,
                word_count: ws.len(),
                alpha_word_count: alpha_words,
                text,
            });
        }
        lines.sort_by(|a, b| {
            a.y_min
                .total_cmp(&b.y_min)
                .then_with(|| a.x_min.total_cmp(&b.x_min))
        });

        if body_y_min.is_finite() && lines.len() >= 10 {
            doc_y_mins.push(body_y_min);
            doc_y_maxs.push(body_y_max);
            doc_x_mins.push(body_x_min);
            doc_x_maxs.push(body_x_max);
        }

        let mut caption_spans: Vec<(String, bool, usize, usize)> = Vec::new();
        let mut has_references_heading = false;
        let mut has_appendix_heading = false;
        let mut wide_prose_lines = 0usize;
        let mut li = 0usize;
        while li < lines.len() {
            let trimmed = lines[li].text.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower == "references" || lower == "bibliography" {
                has_references_heading = true;
            }
            if lines[li].word_count <= 16
                && pdf_appendix_head_re().is_some_and(|re| re.is_match(trimmed))
            {
                has_appendix_heading = true;
            }
            if lines[li].word_count >= 10
                && lines[li].alpha_word_count >= 8
                && (lines[li].x_max - lines[li].x_min) > pg.width_pt * 0.58
            {
                wide_prose_lines += 1;
            }
            if let Some(cap) = pdf_caption_re().and_then(|re| re.captures(trimmed)) {
                let kind = &cap[1];
                let num = &cap[2];
                let is_figure = kind.starts_with("Fig");
                let label = if is_figure {
                    format!("Figure {num}")
                } else {
                    format!("Table {num}")
                };
                let start_idx = li;
                let cap_x = lines[li].x_min;
                let mut prev_y_max = lines[li].y_max;
                let mut end_idx = li;
                while end_idx + 1 < lines.len() {
                    let nxt = &lines[end_idx + 1];
                    if nxt.y_min - prev_y_max <= 4.5
                        && (nxt.x_min - cap_x).abs() <= 18.0
                        && pdf_caption_re().is_none_or(|re| !re.is_match(nxt.text.trim()))
                    {
                        prev_y_max = nxt.y_max;
                        end_idx += 1;
                    } else {
                        break;
                    }
                }
                caption_spans.push((label, is_figure, start_idx, end_idx));
                li = end_idx + 1;
                continue;
            }
            li += 1;
        }

        summaries.push(PageSummary {
            page: pg.page,
            width_pt: pg.width_pt,
            height_pt: pg.height_pt,
            lines,
            words: kept_words,
            body_y_min,
            body_y_max,
            caption_spans,
            has_references_heading,
            has_appendix_heading,
            wide_prose_lines,
        });
    }

    let percentile = |vals: &mut [f64], p: f64, fallback: f64| -> f64 {
        if vals.is_empty() {
            return fallback;
        }
        vals.sort_by(|a, b| a.total_cmp(b));
        let idx = ((vals.len() - 1) as f64 * p).round() as usize;
        vals[idx.min(vals.len() - 1)]
    };

    let ref_h = summaries.first().map_or(792.0, |s| s.height_pt);
    let ref_w = summaries.first().map_or(612.0, |s| s.width_pt);
    let usable_top = percentile(&mut doc_y_mins, 0.1, ref_h * 0.085);
    let usable_bottom = percentile(&mut doc_y_maxs, 0.9, ref_h * 0.91);
    let usable_left = percentile(&mut doc_x_mins, 0.1, ref_w * 0.09);
    let usable_right = percentile(&mut doc_x_maxs, 0.9, ref_w * 0.91);
    let usable_h = (usable_bottom - usable_top).max(1.0);
    let text_w = (usable_right - usable_left).max(1.0);

    let mut rows: Vec<Value> = Vec::new();
    let mut first_ref_page: Option<usize> = None;
    let mut first_app_page: Option<usize> = None;
    let mut fig_pages: Vec<usize> = Vec::new();

    for ps in &summaries {
        if first_ref_page.is_none() && ps.has_references_heading {
            first_ref_page = Some(ps.page);
        }
        if first_app_page.is_none()
            && ps.has_appendix_heading
            && first_ref_page.is_some_and(|rp| ps.page >= rp)
        {
            first_app_page = Some(ps.page);
        }
        for (_, is_fig, _, _) in &ps.caption_spans {
            if *is_fig {
                fig_pages.push(ps.page);
            }
        }

        // 1. Lonely single-float page check (non-final pages only).
        if ps.page < total_pages && ps.caption_spans.len() == 1 && ps.body_y_min.is_finite() {
            let (ref label, _, cap_s, cap_e) = ps.caption_spans[0];
            // Check whether the page has any actual prose paragraph (3+ consecutive
            // lines outside the caption with >= 6 words and >= 4 alphabetic words).
            let mut has_prose_para = false;
            let mut run = 0usize;
            let mut prev_y_max = f64::NEG_INFINITY;
            for (idx, ln) in ps.lines.iter().enumerate() {
                if idx >= cap_s && idx <= cap_e {
                    run = 0;
                    prev_y_max = f64::NEG_INFINITY;
                    continue;
                }
                if ln.word_count >= 6 && ln.alpha_word_count >= 4 {
                    if ln.y_min - prev_y_max <= 5.5 {
                        run += 1;
                    } else {
                        run = 1;
                    }
                    prev_y_max = ln.y_max;
                    if run >= 3 {
                        has_prose_para = true;
                        break;
                    }
                } else {
                    run = 0;
                    prev_y_max = f64::NEG_INFINITY;
                }
            }

            if !has_prose_para {
                let top_gap = (ps.body_y_min - usable_top).max(0.0);
                let bottom_gap = (usable_bottom - ps.body_y_max).max(0.0);
                let ink_span = (ps.body_y_max - ps.body_y_min).max(0.0);
                let centered = top_gap >= bottom_gap * 0.6;
                let effective_h = if centered {
                    (usable_h - 2.0 * bottom_gap).max(ink_span)
                } else {
                    (ps.body_y_max - usable_top).max(ink_span)
                };
                let effective_fill = (effective_h / usable_h).clamp(0.0, 1.0);
                if effective_fill < LATEX_KERNEL_FLOATPAGEFRACTION {
                    rows.push(check_row(
                        "error",
                        "lonely_float_page",
                        &format!(
                            "Page {} is an underfilled single-float page containing only {label} (~{:.0}% of text height, below LaTeX's 50% \\floatpagefraction); prefer [t]/[tb] instead of [p], reduce figure height or pair floats, and raise \\floatpagefraction / \\dbltopfraction",
                            ps.page,
                            effective_fill * 100.0
                        ),
                        "",
                        Some(ps.page as i64),
                    ));
                }
            }
        }

        // 2. Skinny rendered full-width / one-column table check.
        let is_one_col_page = ps.wide_prose_lines >= 3;
        for (ci, (label, is_fig, cap_s, cap_e)) in ps.caption_spans.iter().enumerate() {
            if *is_fig {
                continue;
            }
            let cap_w = (ps.lines[*cap_s].x_max - ps.lines[*cap_s].x_min).max(0.0);
            if !is_one_col_page && cap_w <= SINGLE_COLUMN_MAX_WIDTH_FRACTION * text_w {
                continue;
            }
            let cap_bottom = ps.lines[*cap_e].y_max;
            let next_cap_top = ps
                .caption_spans
                .get(ci + 1)
                .map_or(usable_bottom + 8.0, |(_, _, ns, _)| ps.lines[*ns].y_min);

            // Collect body words immediately below the caption, grouped into horizontal rows.
            let mut band_rows: Vec<(f64, f64, f64, f64, usize)> = Vec::new(); // (y_min, y_max, x_min, x_max, words)
            let mut below: Vec<&crate::document_engine::PdfWordBox> = ps
                .words
                .iter()
                .filter(|w| w.y_min >= cap_bottom + 1.0 && w.y_max <= next_cap_top - 1.0)
                .collect();
            below.sort_by(|a, b| {
                a.y_min
                    .total_cmp(&b.y_min)
                    .then_with(|| a.x_min.total_cmp(&b.x_min))
            });
            for w in below {
                if let Some(last) = band_rows.last_mut() {
                    let last_mid = 0.5 * (last.0 + last.1);
                    let w_mid = 0.5 * (w.y_min + w.y_max);
                    if (w_mid - last_mid).abs() <= 3.0 {
                        last.0 = last.0.min(w.y_min);
                        last.1 = last.1.max(w.y_max);
                        last.2 = last.2.min(w.x_min);
                        last.3 = last.3.max(w.x_max);
                        last.4 += 1;
                        continue;
                    }
                    if w.y_min - last.1 > 22.0 {
                        break;
                    }
                } else if w.y_min - cap_bottom > 28.0 {
                    break;
                }
                band_rows.push((w.y_min, w.y_max, w.x_min, w.x_max, 1));
            }
            // Stop before any trailing full-width prose line that follows the table.
            let mut table_rows = Vec::new();
            for row in band_rows {
                if row.3 - row.2 > 0.70 * text_w && row.4 >= 10 {
                    break;
                }
                table_rows.push(row);
            }
            if table_rows.len() < 2 {
                continue;
            }
            let tbl_x_min = table_rows.iter().map(|r| r.2).fold(f64::INFINITY, f64::min);
            let tbl_x_max = table_rows
                .iter()
                .map(|r| r.3)
                .fold(f64::NEG_INFINITY, f64::max);
            let tbl_w = (tbl_x_max - tbl_x_min).max(0.0);
            let left_margin = (tbl_x_min - usable_left).max(0.0);
            let right_margin = (usable_right - tbl_x_max).max(0.0);
            if tbl_w > 1.0
                && tbl_w < HALF_COLUMN_WIDTH_FRACTION * text_w
                && left_margin >= 0.15 * text_w
                && right_margin >= 0.15 * text_w
            {
                rows.push(check_row(
                    "warning",
                    "skinny_rendered_table",
                    &format!(
                        "Page {}: {label} renders at only {:.0}/{:.0} pt ({:.0}% of text width) with wide blank side margins; pair adjacent narrow tables in minipages, relax \\scriptsize/\\tabcolsep, or use tabular*/tabularx or a two-column layout",
                        ps.page,
                        tbl_w,
                        text_w,
                        (tbl_w / text_w) * 100.0
                    ),
                    "",
                    Some(ps.page as i64),
                ));
            }
        }
    }

    // 3. Deferred body figures / 0 rendered figures through References.
    if let Some(ref_p) = first_ref_page {
        if !fig_pages.is_empty() && fig_pages.iter().all(|&p| p > ref_p) {
            let app_p = first_app_page.unwrap_or(usize::MAX);
            let post_ref_pre_app: Vec<usize> = fig_pages
                .iter()
                .copied()
                .filter(|&p| p > ref_p && p < app_p)
                .collect();
            let min_fp = fig_pages.iter().copied().min().unwrap_or(ref_p + 1);
            let max_fp = fig_pages.iter().copied().max().unwrap_or(min_fp);
            let range_str = if min_fp == max_fp {
                format!("page {min_fp}")
            } else {
                format!("pages {min_fp}–{max_fp}")
            };
            if !post_ref_pre_app.is_empty() {
                rows.push(check_row(
                    "error",
                    "deferred_body_figures",
                    &format!(
                        "Pages 1–{ref_p} (through References) contain 0 rendered figures; all {} figure(s) were deferred onto {range_str}. Reduce oversized figure* height/width, use [t]/[tb], or raise \\dbltopfraction and \\topfraction (e.g. 0.9) so figures stay inside the main body",
                        fig_pages.len()
                    ),
                    "",
                    Some(min_fp as i64),
                ));
            } else if first_app_page.is_some() {
                rows.push(check_row(
                    "error",
                    "main_body_zero_figures",
                    &format!(
                        "Pages 1–{ref_p} (through References) contain 0 rendered figures; all {} figure(s) appear inside the appendix ({range_str}). Promote at least one flagship overview/result figure into the main body",
                        fig_pages.len()
                    ),
                    "",
                    Some(1),
                ));
            }
        }
    }

    rows
}

/// Optional poppler `pdftotext -bbox-layout` wrapper matching [`fonts_rows`] and [`image_dpi_rows`].
pub fn lonely_float_page_rows(output: Option<&str>) -> Vec<Value> {
    let Some(xml) = output else {
        return vec![check_row(
            "info",
            "pdf_layout_check_failed",
            "pdftotext -bbox-layout probe timed out or failed; lonely-float and deferred-figure layout not verified",
            "",
            None,
        )];
    };
    audit_pdf_layout_from_bbox_xml(xml)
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
        referenced_keys.extend(reference_targets(&src.text).map(|(_, key)| key.to_string()));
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

    // 13. Human-readability & layout QA checks (figure balance, tables, table readability)
    all_rows.extend(layout_quality_rows(tex_files));
    all_rows.extend(crate::table_readability::table_readability_rows(tex_files));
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

/// Preserve byte ranges so consumers can read a same-line body after a nested title.
pub(crate) struct SectionHeading {
    pub span: std::ops::Range<usize>,
    pub line: i64,
    pub kind: String,
    pub title: String,
}

pub(crate) fn section_headings(text: &str) -> impl Iterator<Item = SectionHeading> + '_ {
    layout_section_pattern().captures_iter(text).map(|caps| {
        let full = caps.get_match();
        let (title, end) = extract_braced_escaped(text, full.end() - 1)
            .unwrap_or_else(|| (String::new(), full.end()));
        SectionHeading {
            span: full.start()..end,
            line: line_at(text, full.start()),
            kind: caps[1].to_string(),
            title,
        }
    })
}

pub fn iter_section_headings(text: &str) -> Vec<(i64, String, String)> {
    section_headings(text)
        .map(|h| (h.line, h.kind, h.title))
        .collect()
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

fn mediabox_bytes_re() -> Option<&'static regex::bytes::Regex> {
    static RE: OnceLock<Option<regex::bytes::Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        regex::bytes::Regex::new(
            r"(?-u)/MediaBox\s*\[\s*([\d.+-]+)\s+([\d.+-]+)\s+([\d.+-]+)\s+([\d.+-]+)\s*\]",
        )
        .ok()
    })
    .as_ref()
}

fn pdf_page_bytes_re() -> Option<&'static regex::bytes::Regex> {
    static RE: OnceLock<Option<regex::bytes::Regex>> = OnceLock::new();
    RE.get_or_init(|| regex::bytes::Regex::new(r"(?-u)/Type\s*/Page").ok())
        .as_ref()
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
                && entry.file_type().is_ok_and(|ft| ft.is_file())
            {
                tex_files.push(p);
            }
        }
    }
    tex_files.sort();
    let max_bytes = crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES as u64;
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for tex in tex_files {
        if let Ok(bytes) = crate::build_runner::read_regular_nofollow_bounded(&tex, max_bytes) {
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

fn read_pdf_file_bounded(path: &Path) -> PaperResult<Vec<u8>> {
    let limit = crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES;
    crate::build_runner::read_regular_nofollow_bounded(path, limit as u64).map_err(|e| {
        if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidData {
            PaperError::build_error("pdf_limit", format!("PDF exceeds {limit}-byte limit"))
        } else if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidInput {
            PaperError::build_error("pdf_path", "PDF input must be a regular file")
        } else {
            PaperError::build_error("pdf_path", format!("Cannot read PDF safely: {e}"))
        }
    })
}

fn count_pdf_pages_in_bytes(bytes: &[u8]) -> Option<usize> {
    let re = pdf_page_bytes_re()?;
    let mut count = 0usize;
    for m in re.find_iter(bytes) {
        if bytes.get(m.end()).copied() != Some(b's') {
            count += 1;
        }
    }
    (count > 0).then_some(count)
}

/// Op: `pages_from_pdf_bytes`
pub fn pages_from_pdf_bytes(payload: &Value) -> PaperResult<Value> {
    let count = if let Some(path) = payload.get("pdf_path").and_then(Value::as_str) {
        let bytes = read_pdf_file_bounded(Path::new(path))?;
        count_pdf_pages_in_bytes(&bytes)
    } else if let Some(b64) = payload.get("data_b64").and_then(Value::as_str) {
        let bytes = crate::build_ops::base64_decode_strict(b64).unwrap_or_default();
        count_pdf_pages_in_bytes(&bytes)
    } else {
        let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
        count_pdf_pages_in_bytes(text.as_bytes())
    };
    Ok(match count {
        Some(n) => json!(n),
        None => Value::Null,
    })
}

fn mediabox_height_in_bytes(bytes: &[u8]) -> Option<f64> {
    let cap = mediabox_bytes_re()?.captures(bytes)?;
    let y0: f64 = std::str::from_utf8(cap.get(2)?.as_bytes())
        .ok()?
        .parse()
        .ok()?;
    let y1: f64 = std::str::from_utf8(cap.get(4)?.as_bytes())
        .ok()?
        .parse()
        .ok()?;
    let h = y1 - y0;
    (h.is_finite() && h > 0.0).then_some(h)
}

/// Op: `parse_mediabox_height_text`
pub fn parse_mediabox_height_text(payload: &Value) -> PaperResult<Value> {
    if let Some(path) = payload.get("pdf_path").and_then(Value::as_str) {
        if let Ok(bytes) = read_pdf_file_bounded(Path::new(path)) {
            if let Some(h) = mediabox_height_in_bytes(&bytes) {
                return Ok(json!(h));
            }
        }
    }
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        if let Some(h) = mediabox_height_in_bytes(text.as_bytes()) {
            return Ok(json!(h));
        }
    }
    if let Some(chunks) = payload.get("chunks").and_then(Value::as_array) {
        for chunk in chunks {
            if let Some(s) = chunk.as_str() {
                if let Some(h) = mediabox_height_in_bytes(s.as_bytes()) {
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

fn confine_path_in_workdir(canon_wd: &Path, raw: &str) -> PaperResult<PathBuf> {
    let raw_path = Path::new(raw);
    let _ = crate::build_runner::sources::contained_path(canon_wd, raw_path).map_err(|_| {
        PaperError::build_error("source_path", "Source must exist inside the project root")
    })?;
    Ok(if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        canon_wd.join(raw_path)
    })
}

/// Op: `section_page_map_from_dir`
pub fn section_page_map_from_dir(payload: &Value) -> PaperResult<Value> {
    let workdir = payload.get("workdir").and_then(Value::as_str).unwrap_or("");
    let wd = std::path::Path::new(workdir);
    let canon_wd = crate::build_runner::sources::canonical(wd)
        .map_err(|_| PaperError::build_error("source_path", "Source root is unavailable"))?;
    let root_arg = payload
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let root_path = if let Some(r) = root_arg {
        let candidate = confine_path_in_workdir(&canon_wd, r)?;
        let _ = crate::build_runner::open_regular_nofollow(&candidate).map_err(|_| {
            PaperError::build_error(
                "source_path",
                "Source must be a regular file inside the project root",
            )
        })?;
        candidate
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
        confine_path_in_workdir(&canon_wd, found["path"].as_str().unwrap_or(""))?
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
    let source_path = confine_path_in_workdir(&canon_wd, source_rel)?;
    let max_bytes = crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES as u64;
    let source_bytes = crate::build_runner::read_regular_nofollow_bounded(&source_path, max_bytes)
        .map_err(|e| {
            if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidData {
                PaperError::build_error("source_limit", "Paper input exceeds the file byte limit")
            } else {
                PaperError::build_error(
                    "source_path",
                    "Source must be a regular file inside the project root",
                )
            }
        })?;
    let text = String::from_utf8_lossy(&source_bytes).into_owned();

    let mut tags = parsed.tags_for_label(source_rel);
    if tags.is_empty() {
        tags = parsed.tags_for_label(&root_name);
    }

    let log_text = crate::build_runner::read_regular_nofollow_bounded(
        &canon_wd.join(format!("{stem}.log")),
        max_bytes,
    )
    .ok()
    .map(|b| String::from_utf8_lossy(&b).into_owned());
    let pdf_path = canon_wd.join(format!("{stem}.pdf"));
    let pdf_bytes = read_pdf_file_bounded(&pdf_path).ok();

    let mut pages = pages_from_log_text(log_text.as_deref());
    if pages.is_none() {
        if let Some(ref pb) = pdf_bytes {
            pages = count_pdf_pages_in_bytes(pb).map(|n| n as i64);
        }
    }

    let mut page_height = payload.get("mediabox_height").and_then(Value::as_f64);
    if page_height.is_none() {
        if let Some(ref pb) = pdf_bytes {
            page_height = mediabox_height_in_bytes(pb);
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

/// Normalize a declared `entry_tex` metadata path. The value must be a
/// non-empty, normalized relative `.tex`/`.ltx` path using `/` separators and
/// never contain `.`/`..` segments, a leading slash, or a drive prefix.
pub fn normalize_entry_tex_rel(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    let last = parts.last()?;
    let lower = last.to_ascii_lowercase();
    if !(lower.ends_with(".tex") || lower.ends_with(".ltx")) {
        return None;
    }
    Some(parts.join("/"))
}

/// Read the `entry_tex` declaration from a parsed `.tofu_paper_meta.json`.
pub fn declared_entry_tex(meta: &Value) -> Option<String> {
    let raw = meta.get("entry_tex")?.as_str()?;
    normalize_entry_tex_rel(raw)
}

fn safe_entry_regular_file(canon_root: &Path, candidate: &Path) -> Option<PathBuf> {
    let rel = candidate
        .strip_prefix(canon_root)
        .ok()?
        .components()
        .map(|c| match c {
            Component::Normal(seg) => Some(seg.to_os_string()),
            Component::CurDir => None,
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if rel.is_empty() {
        return None;
    }
    let mut cursor = canon_root.to_path_buf();
    let mut last = None;
    for seg in rel {
        cursor.push(seg);
        let meta = std::fs::symlink_metadata(&cursor).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        last = Some(meta);
    }
    let meta = last?;
    meta.file_type().is_file().then_some(cursor)
}

/// Resolve a `entry_tex` declaration found in `meta_dir/.tofu_paper_meta.json`.
/// The path is relative to `meta_dir` and must resolve inside `canon_root`.
pub fn resolve_declared_entry_tex(
    canon_root: &Path,
    meta_dir: &Path,
    meta: &Value,
) -> Option<(PathBuf, String)> {
    let rel = declared_entry_tex(meta)?;
    let resolved = safe_entry_regular_file(canon_root, &meta_dir.join(&rel))?;
    let rel_from_root = resolved
        .strip_prefix(canon_root)
        .ok()?
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    (!rel_from_root.is_empty()).then_some((resolved, rel_from_root))
}

fn entry_input_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:input|include|subfile|import\{[^}]*\})\s*\{([^}]+)\}")
            .expect("valid entry input regex")
    })
}

fn entry_bib_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:bibliography|addbibresource)\s*(?:\[[^\]]*\])?\s*\{([^}]+)\}")
            .expect("valid entry bib regex")
    })
}

fn resolve_entry_child(canon_root: &Path, bases: &[&Path], raw: &str) -> Option<PathBuf> {
    let cleaned = raw.trim().trim_matches('"');
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains("..")
        || cleaned.contains('\\')
    {
        return None;
    }
    let has_ext = cleaned.to_ascii_lowercase().ends_with(".tex")
        || cleaned.to_ascii_lowercase().ends_with(".ltx");
    let mut names = vec![cleaned.to_owned()];
    if !has_ext {
        names.push(format!("{cleaned}.tex"));
        names.push(format!("{cleaned}.ltx"));
    }
    for base in bases {
        for name in &names {
            if let Some(found) = safe_entry_regular_file(canon_root, &base.join(name)) {
                return Some(found);
            }
        }
    }
    None
}

fn rel_posix_under(canon_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(canon_root).ok()?;
    let parts = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Collect the declared entry's `\input`/`\include`/`\subfile` tree in reading
/// order, plus only bibliography files referenced by that tree (or sibling
/// `.bib` files in the entry's own directory when none are referenced).
fn collect_entry_sources(
    canon_root: &Path,
    main_rel: &str,
    budget_bytes: usize,
) -> PaperResult<(Vec<ScannedSourceTriple>, Vec<ScannedSourceTriple>)> {
    let normalized = normalize_entry_tex_rel(main_rel)
        .ok_or_else(|| PaperError::build_error("source_path", "Invalid entry_tex path"))?;
    let main_path =
        safe_entry_regular_file(canon_root, &canon_root.join(&normalized)).ok_or_else(|| {
            PaperError::build_error(
                "source_path",
                format!("Declared entry_tex {normalized:?} is missing or unsafe"),
            )
        })?;
    let main_dir = main_path.parent().unwrap_or(canon_root).to_path_buf();
    let main_rel_root = rel_posix_under(canon_root, &main_path).unwrap_or(normalized);
    let mut tex: Vec<ScannedSourceTriple> = Vec::new();
    let mut bib_refs: Vec<(PathBuf, String)> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut used_bytes = 0usize;

    fn walk(
        canon_root: &Path,
        main_dir: &Path,
        path: &Path,
        budget_bytes: usize,
        used_bytes: &mut usize,
        visited: &mut HashSet<PathBuf>,
        tex: &mut Vec<ScannedSourceTriple>,
        bib_refs: &mut Vec<(PathBuf, String)>,
    ) {
        if tex.len() >= CHECK_MAX_SOURCE_FILES || !visited.insert(path.to_path_buf()) {
            return;
        }
        let remaining = budget_bytes.saturating_sub(*used_bytes).saturating_add(1);
        let Ok(data) = crate::build_runner::read_regular_nofollow_bounded(path, remaining as u64)
        else {
            return;
        };
        if data.len() > remaining || *used_bytes > budget_bytes {
            return;
        }
        *used_bytes += data.len();
        let raw = String::from_utf8_lossy(&data).into_owned();
        let stripped = crate::bib_citations::strip_tex_comments(&raw);
        let rel = rel_posix_under(canon_root, path).unwrap_or_default();
        let cur_dir = path.parent().unwrap_or(main_dir).to_path_buf();
        for cap in entry_bib_re().captures_iter(&stripped) {
            if let Some(m) = cap.get(1) {
                for b in m.as_str().split(',') {
                    let clean = b.trim();
                    if !clean.is_empty() && !clean.contains("..") {
                        bib_refs.push((cur_dir.clone(), clean.to_owned()));
                    }
                }
            }
        }
        let mut children = Vec::new();
        for cap in entry_input_re().captures_iter(&stripped) {
            if let Some(m) = cap.get(1) {
                children.push(m.as_str().to_owned());
            }
        }
        tex.push((rel, raw, stripped));
        let cur_dir = path.parent().unwrap_or(main_dir);
        for child in children {
            if let Some(found) =
                resolve_entry_child(canon_root, &[cur_dir, main_dir, canon_root], &child)
            {
                walk(
                    canon_root,
                    main_dir,
                    &found,
                    budget_bytes,
                    used_bytes,
                    visited,
                    tex,
                    bib_refs,
                );
            }
        }
    }

    walk(
        canon_root,
        &main_dir,
        &main_path,
        budget_bytes,
        &mut used_bytes,
        &mut visited,
        &mut tex,
        &mut bib_refs,
    );

    let mut bibs: Vec<ScannedSourceTriple> = Vec::new();
    let mut seen_bibs: HashSet<PathBuf> = HashSet::new();
    let had_bib_declaration = !bib_refs.is_empty();
    for (source_dir, raw_bib) in &bib_refs {
        let with_ext = if raw_bib.to_ascii_lowercase().ends_with(".bib") {
            raw_bib.clone()
        } else {
            format!("{raw_bib}.bib")
        };
        if let Some(found) = resolve_entry_child(
            canon_root,
            &[source_dir.as_path(), &main_dir, canon_root],
            &with_ext,
        ) {
            if seen_bibs.insert(found.clone()) {
                if let Ok(data) = crate::build_runner::read_regular_nofollow_bounded(
                    &found,
                    budget_bytes.saturating_add(1) as u64,
                ) {
                    if let Some(rel) = rel_posix_under(canon_root, &found) {
                        let raw = String::from_utf8_lossy(&data).into_owned();
                        bibs.push((rel, raw.clone(), raw));
                    }
                }
            }
        }
    }
    if bibs.is_empty() && !had_bib_declaration {
        if let Ok(rd) = std::fs::read_dir(&main_dir) {
            let mut direct: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .map(|e| e.to_string_lossy().eq_ignore_ascii_case("bib"))
                        .unwrap_or(false)
                })
                .filter_map(|p| safe_entry_regular_file(canon_root, &p))
                .collect();
            direct.sort();
            for found in direct {
                if let Ok(data) = crate::build_runner::read_regular_nofollow_bounded(
                    &found,
                    budget_bytes.saturating_add(1) as u64,
                ) {
                    if let Some(rel) = rel_posix_under(canon_root, &found) {
                        let raw = String::from_utf8_lossy(&data).into_owned();
                        bibs.push((rel, raw.clone(), raw));
                    }
                }
            }
        }
    }
    let _ = main_rel_root;
    Ok((tex, bibs))
}

/// Public entry-point for expanding a manuscript's `\input`/`\include`/`\subfile`
/// tree in document reading order, together with the `.bib` files declared by
/// `\bibliography{...}` / `\addbibresource{...}` across that tree (falling back
/// to sibling `.bib` files beside the entry when none are declared).
pub fn expand_entry_sources(
    root: &Path,
    main_file: &str,
) -> PaperResult<(Vec<ScannedSourceTriple>, Vec<ScannedSourceTriple>)> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| PaperError::build_error("source_path", "Source root is unavailable"))?;
    collect_entry_sources(&canon_root, main_file, CHECK_SOURCE_BUDGET_BYTES)
}

/// Resolve an explicit `entry_tex` declaration from `<root>/.tofu_paper_meta.json`.
fn declared_entry_in_root(root: &Path) -> PaperResult<Option<(PathBuf, String)>> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| PaperError::build_error("source_path", "Source root is unavailable"))?;
    let meta_path = canon_root.join(".tofu_paper_meta.json");
    let Ok(bytes) = crate::build_runner::read_regular_nofollow_bounded(&meta_path, 1 << 20) else {
        return Ok(None);
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(None);
    };
    Ok(resolve_declared_entry_tex(&canon_root, &canon_root, &val))
}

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
        let Ok(data) = crate::build_runner::read_regular_nofollow_bounded(path, remaining as u64)
        else {
            return;
        };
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
    let main_file = payload
        .get("main_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let budget_bytes = payload
        .get("budget_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(CHECK_SOURCE_BUDGET_BYTES);
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| PaperError::build_error("source_path", "Source root is unavailable"))?;
    let (tex, bibs) = if !main_file.trim().is_empty() {
        collect_entry_sources(&canon_root, main_file.trim(), budget_bytes)?
    } else if let Some((entry_path, entry_rel)) = declared_entry_in_root(&canon_root)? {
        let _ = entry_path;
        collect_entry_sources(&canon_root, &entry_rel, budget_bytes)?
    } else {
        scan_tex_sources_dir_inner(&canon_root, budget_bytes)?
    };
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
        .unwrap_or("")
        .trim();

    let budget_bytes = payload
        .get("budget_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(CHECK_SOURCE_BUDGET_BYTES);

    let root =
        std::fs::canonicalize(root_str).unwrap_or_else(|_| std::path::PathBuf::from(root_str));
    let resolved_entry: String = if !main_file.is_empty() {
        main_file.to_owned()
    } else if let Some((_, rel)) = declared_entry_in_root(&root)? {
        rel
    } else if let Some(found) = root
        .read_dir()
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .map(|e| e.to_string_lossy().eq_ignore_ascii_case("tex"))
                .unwrap_or(false)
        })
        .find(|p| {
            std::fs::read_to_string(p)
                .map(|t| t.contains("\\documentclass"))
                .unwrap_or(false)
        })
    {
        rel_posix_under(&root, &found).unwrap_or_default()
    } else {
        String::new()
    };
    let (tex, bibs) = if resolved_entry.is_empty() {
        // No entry could be resolved: never merge arbitrary sibling trees by
        // scanning an entire project root.
        (Vec::new(), Vec::new())
    } else {
        collect_entry_sources(&root, &resolved_entry, budget_bytes)?
    };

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

    let main_dir = root
        .join(&resolved_entry)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.clone());
    let mut dirs: Vec<std::path::PathBuf> = vec![main_dir.clone()];
    if main_dir != root {
        dirs.push(root.clone());
    }
    if let Some(gp_dirs) = res.get("graphicspath_dirs").and_then(Value::as_array) {
        for d in gp_dirs {
            if let Some(ds) = d.as_str() {
                for base in [&main_dir, &root] {
                    if let Ok(cand) = std::fs::canonicalize(base.join(ds)) {
                        if cand.is_dir() && cand.starts_with(&root) && !dirs.contains(&cand) {
                            dirs.push(cand);
                        }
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
    rows.extend(check_wide_figure_pdf_heights(&root, &tex_pairs, &dirs));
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
    let data_len = payload
        .get("data_len")
        .and_then(Value::as_u64)
        .or_else(|| payload.get("size_bytes").and_then(Value::as_u64))
        .unwrap_or(0);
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
        assert_eq!(err.code(), Some("source_path"));

        let err2 = validate_source_records(
            &[
                json!({"path": "a", "content": "x"}),
                json!({"path": "a/b.tex", "content": "y"}),
            ],
            "a/b.tex",
        )
        .unwrap_err();
        assert_eq!(err2.code(), Some("source_path"));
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
    fn build_pdf_size_page_row_accepts_data_len_and_size_bytes_with_precedence() {
        let from_size_bytes = build_pdf_size_page_row(&json!({
            "size_bytes": 1_572_864,
            "pages": 4,
            "build_id": "1234567890ab",
        }))
        .expect("build row from size_bytes");
        assert_eq!(from_size_bytes["code"], "pdf_size_pages");
        assert_eq!(
            from_size_bytes["message"],
            "PDF 1.50 MiB, 4 pages (build 1234567890ab)"
        );

        let from_data_len = build_pdf_size_page_row(&json!({
            "data_len": 2_621_440,
            "pages": 6,
            "build_id": "fedcba987654",
        }))
        .expect("build row from data_len");
        assert_eq!(
            from_data_len["message"],
            "PDF 2.50 MiB, 6 pages (build fedcba987654)"
        );

        let both_present = build_pdf_size_page_row(&json!({
            "data_len": 2_097_152,
            "size_bytes": 5_242_880,
            "pages": 10,
            "build_id": "aaaa",
        }))
        .expect("build row with data_len precedence");
        assert_eq!(
            both_present["message"],
            "PDF 2.00 MiB, 10 pages (build aaaa)"
        );

        let explicit_zero_data_len = build_pdf_size_page_row(&json!({
            "data_len": 0,
            "size_bytes": 524_288,
            "pages": 1,
            "build_id": "dddd",
        }))
        .expect("build row with explicit zero data_len");
        assert_eq!(
            explicit_zero_data_len["message"],
            "PDF 0.00 MiB, 1 pages (build dddd)"
        );

        let null_data_len_falls_back = build_pdf_size_page_row(&json!({
            "data_len": Value::Null,
            "size_bytes": 524_288,
            "pages": 1,
            "build_id": "bbbb",
        }))
        .expect("build row when data_len is null");
        assert_eq!(
            null_data_len_falls_back["message"],
            "PDF 0.50 MiB, 1 pages (build bbbb)"
        );

        let receipt_still_wins = build_pdf_size_page_row(&json!({
            "receipt": {"artifacts": [{"name": "document.pdf", "size_bytes": 3_145_728}]},
            "size_bytes": 524_288,
            "pages": 3,
            "build_id": "cccc",
        }))
        .expect("build row when receipt is present");
        assert_eq!(
            receipt_still_wins["message"],
            "PDF 3.00 MiB, 3 pages (build cccc)"
        );
    }

    #[test]
    fn pages_from_pdf_bytes_rejects_symlink_dir_and_oversized_and_scans_raw_bytes() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let pdf_bytes: &[u8] =
            b"%PDF-1.4\n\xff\xfe\x80\x00/Type /Pages /Type /Page\x81/Type\n/Page\x99/MediaBox [0 0 612 792]\n%%EOF";
        let pdf_path = dir.path().join("sample.pdf");
        std::fs::write(&pdf_path, pdf_bytes).expect("write pdf");

        assert_eq!(
            pages_from_pdf_bytes(&json!({"pdf_path": pdf_path.to_string_lossy()})).unwrap(),
            2
        );
        let b64 = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(pdf_bytes)
        };
        assert_eq!(pages_from_pdf_bytes(&json!({"data_b64": b64})).unwrap(), 2);
        assert_eq!(
            parse_mediabox_height_text(&json!({"pdf_path": pdf_path.to_string_lossy()})).unwrap(),
            792.0
        );
        // Valid PDF containing only `/Type /Pages` (no individual `/Type /Page`) returns null.
        assert_eq!(
            pages_from_pdf_bytes(&json!({"text": "%PDF-1.4 /Type /Pages %%EOF"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            pages_from_pdf_bytes(&json!({"text": "/Type\t/Page/Type\r\n/Page"})).unwrap(),
            2
        );

        // Directory is not a regular file.
        let dir_err =
            pages_from_pdf_bytes(&json!({"pdf_path": dir.path().to_string_lossy()})).unwrap_err();
        assert_eq!(dir_err.code(), Some("pdf_path"));

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.pdf");
            std::os::unix::fs::symlink(&pdf_path, &link_path).expect("symlink pdf");
            let link_err = pages_from_pdf_bytes(&json!({"pdf_path": link_path.to_string_lossy()}))
                .unwrap_err();
            assert_eq!(link_err.code(), Some("pdf_path"));
            assert_eq!(
                parse_mediabox_height_text(&json!({"pdf_path": link_path.to_string_lossy()}))
                    .unwrap(),
                Value::Null
            );
        }

        // Oversized sparse PDF is rejected without allocating/reading unbounded data.
        let big_path = dir.path().join("oversized.pdf");
        {
            let mut file = std::fs::File::create(&big_path).expect("create sparse pdf");
            file.write_all(b"%PDF-1.4\n/Type /Page\n")
                .expect("write pdf header");
            file.set_len((crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .expect("extend sparse pdf");
        }
        let big_err =
            pages_from_pdf_bytes(&json!({"pdf_path": big_path.to_string_lossy()})).unwrap_err();
        assert_eq!(big_err.code(), Some("pdf_limit"));
        assert_eq!(
            parse_mediabox_height_text(&json!({"pdf_path": big_path.to_string_lossy()})).unwrap(),
            Value::Null
        );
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
    fn source_checks_expand_inputs_and_resolve_declared_bibliography() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sections")).unwrap();
        std::fs::write(
            dir.path().join("main.tex"),
            r"\documentclass[11pt]{article}
\begin{document}
\input{sections/body}
\bibliography{references}
\end{document}",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sections/body.tex"),
            "\\section{Conclusion}Known \\citep{alpha2024} and missing \\citep{ghost2025}.\n\\input{sections/body}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("references.bib"),
            "@inproceedings{alpha2024,\n  title={Alpha},\n  author={A. Author},\n  year={2024}\n}\n",
        )
        .unwrap();

        let scanned = scan_tex_sources_dir(&json!({
            "root": dir.path(),
            "main_file": "main.tex",
        }))
        .unwrap();
        let tex_paths: Vec<String> = scanned["tex"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["path"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            tex_paths,
            vec!["main.tex", "sections/body.tex"],
            "{scanned}"
        );
        let bib_paths: Vec<String> = scanned["bibs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["path"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(bib_paths, vec!["references.bib"], "{scanned}");

        let rows = run_source_checks_dir(&json!({
            "root": dir.path(),
            "main_file": "main.tex",
        }))
        .unwrap();
        let rows = rows.as_array().unwrap();
        let undef: Vec<String> = rows
            .iter()
            .filter(|r| r["code"] == "undefined_citation")
            .map(|r| r["message"].as_str().unwrap_or("").to_owned())
            .collect();
        assert!(
            undef.iter().any(|m| m.contains("ghost2025")),
            "missing citation must be reported: {rows:?}"
        );
        assert!(
            !undef.iter().any(|m| m.contains("alpha2024")),
            "references.bib must resolve declared \\bibliography key: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r["code"] == "missing_bibliography"),
            "declared references.bib must be discovered: {rows:?}"
        );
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
            assert_eq!(err.code(), Some("source_path"), "path={bad_path:?}");
        }
        let empty = validate_source_records(&[], "main.tex").unwrap_err();
        assert_eq!(empty.code(), Some("source_limit"));

        let missing_main =
            validate_source_records(&[json!({"path": "sec.tex", "content": "x"})], "main.tex")
                .unwrap_err();
        assert_eq!(missing_main.code(), Some("main_file"));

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

    #[test]
    fn layout_quality_flags_zero_main_figures_and_appendix_dump() {
        let zero_main = r#"
\documentclass{article}
\begin{document}
\section{Intro} Only prose here.
% \includegraphics{commented_out.pdf}
\appendix
\begin{figure}\includegraphics{figs/a.pdf}\end{figure}
\end{document}
"#;
        let rows = layout_quality_rows(&[("main.tex".into(), zero_main.into())]);
        assert!(
            rows.iter()
                .any(|r| r["code"] == "main_body_zero_figures" && r["severity"] == "error"),
            "expected main_body_zero_figures error, got {rows:?}"
        );

        let long_no_fig = format!(
            "\\documentclass{{article}}\\begin{{document}}\\section{{Intro}} {} \\end{{document}}",
            "word ".repeat(1400)
        );
        let rows_long = layout_quality_rows(&[("main.tex".into(), long_no_fig)]);
        assert!(
            rows_long
                .iter()
                .any(|r| r["code"] == "main_body_zero_figures" && r["severity"] == "error"),
            "expected main_body_zero_figures on substantial body, got {rows_long:?}"
        );

        let dump = r#"
\documentclass{article}
\begin{document}
\section{Intro}
\begin{figure}\includegraphics{figs/f1.pdf}\end{figure}
\label{tofu-pipeline-body-end}
\begin{figure}\includegraphics{figs/a1.pdf}\end{figure}
\begin{figure}\begin{tikzpicture}\draw (0,0)--(1,1);\end{tikzpicture}\end{figure}
\begin{figure}\includegraphics{figs/a3.pdf}\end{figure}
\end{document}
"#;
        let rows_dump = layout_quality_rows(&[("main.tex".into(), dump.into())]);
        assert!(
            rows_dump
                .iter()
                .any(|r| r["code"] == "appendix_figure_dump" && r["severity"] == "warning"),
            "expected appendix_figure_dump warning, got {rows_dump:?}"
        );
        assert!(!rows_dump
            .iter()
            .any(|r| r["code"] == "main_body_zero_figures"));

        // Standalone figure `.tex` passed alongside `main.tex` must be ignored.
        let standalone = "\\documentclass{standalone}\\begin{document}\\begin{tikzpicture}\\end{tikzpicture}\\end{document}";
        let rows_with_sa = layout_quality_rows(&[
            ("figures/f1.tex".into(), standalone.into()),
            ("main.tex".into(), zero_main.into()),
        ]);
        assert!(rows_with_sa
            .iter()
            .any(|r| r["code"] == "main_body_zero_figures"));
    }

    #[test]
    fn layout_quality_flags_skinny_and_consecutive_tables_and_exempts_wide_or_paired() {
        let main = r#"
\documentclass{article}
\usepackage{icml2027}
\begin{document}
\twocolumn[\icmltitle{T}]
\begin{figure}\includegraphics{ok.pdf}\end{figure}

% Single-column narrow table in two-column body -> NOT skinny.
\begin{table}[t]\label{tab:single_ok}\begin{tabular}{lccc}\toprule a&b&c&d\\\bottomrule\end{tabular}\end{table}

This is a substantial intervening paragraph explaining the results in full detail across multiple sentences so the next table is clearly separated from the previous table and never considered consecutive by the bridge rule.

% Full-width table* with 3 narrow cols -> SKINNY.
\begin{table*}[t]\label{tab:skinny_star}\begin{tabular}{@{}lcc@{}}\toprule a&b&c\\\bottomrule\end{tabular}\end{table*}

This is another substantial intervening paragraph separating the skinny table from the exempted tables below so each rule is verified independently without triggering a consecutive warning.

% Exempt: wide p{} column, tabularx{\textwidth}, \resizebox{\textwidth}, \extracolsep{\fill}, 2 minipages, 5 cols.
\begin{table*}[t]\begin{tabular}{lrp{5cm}}\toprule a&b&c\\\bottomrule\end{tabular}\end{table*}
This separates the first exempt table with enough words to stay well above the twenty-five word median sentence bridge threshold used for consecutive narrow table grouping.
\begin{table*}[t]\begin{tabularx}{\textwidth}{lXX}\toprule a&b&c\\\bottomrule\end{tabularx}\end{table*}
\begin{table*}[t]\resizebox{\textwidth}{!}{\begin{tabular}{lcc}\toprule a&b&c\\\bottomrule\end{tabular}}\end{table*}
\begin{table*}[t]\begin{tabular*}{\textwidth}{@{\extracolsep{\fill}}lcc}\toprule a&b&c\\\bottomrule\end{tabular*}\end{table*}
\begin{table*}[t]\begin{minipage}{0.48\textwidth}\begin{tabular}{lc}a&b\end{tabular}\end{minipage}\begin{minipage}{0.48\textwidth}\begin{tabular}{lc}c&d\end{tabular}\end{minipage}\end{table*}
\begin{table*}[t]\begin{tabular}{lcccc}\toprule a&b&c&d&e\\\bottomrule\end{tabular}\end{table*}

% Consecutive narrow tables with short bridge -> CONSECUTIVE.
\begin{table}[t]\label{tab:c1}\begin{tabular}{lcr}\toprule a&b&c\\\bottomrule\end{tabular}\end{table}
Short bridge sentence between the two narrow tables.
\begin{table}[t]\label{tab:c2}\begin{tabular}{lcr}\toprule d&e&f\\\bottomrule\end{tabular}\end{table}

\appendix
\onecolumn
\begin{table}[h]\label{tab:app_skinny}\input{tables/app_small}\end{table}
\end{document}
"#;
        let app_small =
            "\\begin{tabular}{@{}rrrr@{}}\\toprule 1&2&3&4\\\\\\bottomrule\\end{tabular}";
        let rows = layout_quality_rows(&[
            ("main.tex".into(), main.into()),
            ("tables/app_small.tex".into(), app_small.into()),
        ]);
        let skinny: Vec<&Value> = rows
            .iter()
            .filter(|r| r["code"] == "skinny_table_layout")
            .collect();
        assert_eq!(skinny.len(), 2, "expected 2 skinny tables, got {skinny:?}");
        assert!(skinny[0]["message"]
            .as_str()
            .unwrap()
            .contains("tab:skinny_star"));
        assert!(skinny[1]["message"]
            .as_str()
            .unwrap()
            .contains("tab:app_skinny"));

        let consec: Vec<&Value> = rows
            .iter()
            .filter(|r| r["code"] == "consecutive_skinny_tables")
            .collect();
        assert_eq!(
            consec.len(),
            1,
            "expected 1 consecutive pair, got {consec:?}"
        );
        assert!(consec[0]["message"].as_str().unwrap().contains("tab:c1"));
        assert!(consec[0]["message"].as_str().unwrap().contains("tab:c2"));

        // Verify `document_engine::booktabs_table_quality_audit` blocks skinny full-width `table*`.
        let bt = crate::document_engine::booktabs_table_quality_audit(&[(
            "tab_skinny.tex".into(),
            "\\begin{table*}\\label{tab:s}\\caption{Short.}\\begin{tabular}{lcc}\\toprule a&b&c\\\\\\bottomrule\\end{tabular}\\end{table*}".into(),
        )]);
        assert_eq!(bt["passed"], false, "{bt}");
        assert!(
            bt["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap_or("").contains("skinny_table_layout")),
            "expected delegated skinny_table_layout error, got {bt}"
        );

        // Verify oversized `figure*[t]` (explicit height > \dbltopfraction) & PDF MediaBox height check.
        let oversized_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[height=0.72\\textheight]{tall.pdf}\\caption{Tall.}\\end{figure*}\n\\end{document}\n";
        let ov_rows = layout_quality_rows(&[("main.tex".into(), oversized_tex.into())]);
        assert!(
            ov_rows
                .iter()
                .any(|r| r["code"] == "oversized_double_column_float" && r["severity"] == "error"),
            "expected oversized_double_column_float error, got {ov_rows:?}"
        );
        // Same figure WITH `[tp]` or `\renewcommand{\dbltopfraction}{0.9}` passes.
        let ok_dbl = "\\documentclass{article}\n\\usepackage{icml2027}\n\\renewcommand{\\dbltopfraction}{0.9}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[height=0.72\\textheight]{tall.pdf}\\caption{Tall.}\\end{figure*}\n\\end{document}\n";
        assert!(!layout_quality_rows(&[("main.tex".into(), ok_dbl.into())])
            .iter()
            .any(|r| r["code"] == "oversized_double_column_float"));

        // Verify PDF MediaBox aspect-ratio detection on a 6.77x6.64 in figure (exact `fig_curves` geometry).
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("figs")).expect("mkdir");
        std::fs::write(
            tmp.path().join("figs/tall_curve.pdf"),
            b"%PDF-1.4\n1 0 obj <</Type /Page /MediaBox [ 0 0 487.22 478.40 ]>> endobj\n%%EOF\n",
        )
        .expect("write pdf");
        let main_pdf_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[width=0.86\\textwidth]{figs/tall_curve}\\caption{Four-line observed recall caption describing six curves across annotation fractions and seeds with exact token interpolation and pre-registered crossover threshold markers and ceiling reference lines.}\\end{figure*}\n\\end{document}\n";
        let pdf_rows = check_wide_figure_pdf_heights(
            tmp.path(),
            &[("main.tex".into(), main_pdf_tex.into())],
            &[tmp.path().to_path_buf()],
        );
        assert!(
            pdf_rows
                .iter()
                .any(|r| r["code"] == "oversized_double_column_float" && r["severity"] == "error"),
            "expected PDF MediaBox oversized_double_column_float error, got {pdf_rows:?}"
        );
    }

    #[test]
    fn pdf_layout_bbox_flags_lonely_float_skinny_table_and_deferred_figures() {
        let mut xml = String::from("<doc>\n");
        // Page 1: normal dense one-column prose page ending with References heading.
        xml.push_str("<page width=\"612\" height=\"792\">\n");
        for i in 0..45 {
            let y = 70.0 + (i as f64) * 14.0;
            xml.push_str(&format!(
                "<line>\n\
                 <word xMin=\"55\" yMin=\"{y}\" xMax=\"120\" yMax=\"{y2}\">Normal</word>\n\
                 <word xMin=\"125\" yMin=\"{y}\" xMax=\"200\" yMax=\"{y2}\">academic</word>\n\
                 <word xMin=\"205\" yMin=\"{y}\" xMax=\"280\" yMax=\"{y2}\">paragraph</word>\n\
                 <word xMin=\"285\" yMin=\"{y}\" xMax=\"350\" yMax=\"{y2}\">sentence</word>\n\
                 <word xMin=\"355\" yMin=\"{y}\" xMax=\"420\" yMax=\"{y2}\">explaining</word>\n\
                 <word xMin=\"425\" yMin=\"{y}\" xMax=\"480\" yMax=\"{y2}\">results</word>\n\
                 <word xMin=\"485\" yMin=\"{y}\" xMax=\"542\" yMax=\"{y2}\">clearly</word>\n\
                 </line>\n",
                y2 = y + 9.0
            ));
        }
        xml.push_str("<line>\n<word xMin=\"55\" yMin=\"710\" xMax=\"120\" yMax=\"722\">References</word>\n</line>\n</page>\n");

        // Page 2: lonely single-float page (Figure 1 centered at y=270..515, ~38% fill)
        // WITH 20 ICML monotonic review line numbers in left margin.
        xml.push_str("<page width=\"612\" height=\"792\">\n");
        xml.push_str("<line>\n<word xMin=\"188\" yMin=\"48\" xMax=\"409\" yMax=\"56\">RunningHeader</word>\n</line>\n");
        for i in 0..20 {
            let y = 70.0 + (i as f64) * 32.0;
            let n = 100 + i;
            xml.push_str(&format!(
                "<line>\n<word xMin=\"32\" yMin=\"{y}\" xMax=\"46\" yMax=\"{y2}\">{n}</word>\n</line>\n",
                y2 = y + 8.0
            ));
        }
        xml.push_str("<line>\n<word xMin=\"180\" yMin=\"270\" xMax=\"360\" yMax=\"279\">Panel title</word>\n</line>\n");
        xml.push_str("<line>\n<word xMin=\"55\" yMin=\"490\" xMax=\"90\" yMax=\"499\">Figure</word>\n<word xMin=\"94\" yMin=\"490\" xMax=\"104\" yMax=\"499\">1.</word>\n<word xMin=\"108\" yMin=\"490\" xMax=\"540\" yMax=\"499\">Deferred lonely figure caption.</word>\n</line>\n");
        xml.push_str("<line>\n<word xMin=\"295\" yMin=\"740\" xMax=\"305\" yMax=\"749\">2</word>\n</line>\n</page>\n");

        // Page 3: Appendix page with a centered skinny full-width Table 10 (x=210..390 -> 37% of 487pt).
        xml.push_str("<page width=\"612\" height=\"792\">\n");
        xml.push_str("<line>\n<word xMin=\"55\" yMin=\"72\" xMax=\"68\" yMax=\"82\">A.</word>\n<word xMin=\"72\" yMin=\"72\" xMax=\"160\" yMax=\"82\">Appendix</word>\n</line>\n");
        xml.push_str("<line>\n<word xMin=\"55\" yMin=\"120\" xMax=\"88\" yMax=\"129\">Table</word>\n<word xMin=\"92\" yMin=\"120\" xMax=\"106\" yMax=\"129\">10.</word>\n<word xMin=\"110\" yMin=\"120\" xMax=\"542\" yMax=\"129\">Wide caption spanning the entire one-column text block.</word>\n</line>\n");
        for r in 0..5 {
            let y = 140.0 + (r as f64) * 11.0;
            xml.push_str(&format!(
                "<line>\n<word xMin=\"210\" yMin=\"{y}\" xMax=\"240\" yMax=\"{y2}\">0.1</word>\n\
                 <word xMin=\"350\" yMin=\"{y}\" xMax=\"390\" yMax=\"{y2}\">0.95</word>\n</line>\n",
                y2 = y + 8.0
            ));
        }
        xml.push_str("</page>\n");

        // Page 4: full-page textless raster figure (caption at very bottom y=700..712) -> NOT lonely.
        xml.push_str("<page width=\"612\" height=\"792\">\n");
        xml.push_str("<line>\n<word xMin=\"55\" yMin=\"700\" xMax=\"90\" yMax=\"710\">Figure</word>\n<word xMin=\"94\" yMin=\"700\" xMax=\"104\" yMax=\"710\">2.</word>\n<word xMin=\"108\" yMin=\"700\" xMax=\"540\" yMax=\"710\">Full-page raster visual.</word>\n</line>\n");
        xml.push_str("</page>\n</doc>\n");

        let rows = audit_pdf_layout_from_bbox_xml(&xml);
        assert!(
            rows.iter()
                .any(|r| r["code"] == "lonely_float_page" && r["line"] == 2),
            "expected lonely_float_page on page 2, got {rows:?}"
        );
        assert!(!rows
            .iter()
            .any(|r| r["code"] == "lonely_float_page" && r["line"] == 4));
        assert!(
            rows.iter()
                .any(|r| r["code"] == "skinny_rendered_table" && r["line"] == 3),
            "expected skinny_rendered_table on page 3, got {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| r["code"] == "deferred_body_figures" && r["severity"] == "error"),
            "expected deferred_body_figures error, got {rows:?}"
        );
        assert_eq!(
            lonely_float_page_rows(None)[0]["code"],
            "pdf_layout_check_failed"
        );

        // Verify `document_engine::audit_pdf_visual_geometry` delegates cleanly.
        let vga = crate::document_engine::audit_pdf_visual_geometry(
            &xml,
            crate::document_engine::PdfVisualMode::ManuscriptPage {
                two_column: false,
                margin_left_pt: 50.0,
                margin_right_pt: 50.0,
                is_acl_review: false,
            },
        );
        assert_eq!(vga["passed"], false);
        assert!(vga["layout_findings"].as_array().unwrap().len() >= 3);
    }

    #[cfg(unix)]
    #[test]
    fn section_page_map_and_scans_enforce_containment_and_nofollow() {
        use std::sync::mpsc;
        use std::time::Duration;

        fn finish_within<T: Send + 'static>(
            label: &str,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = tx.send(f());
            });
            let value = rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("{label} blocked past 2s timeout"));
            let _ = handle.join();
            value
        }

        fn mkfifo(path: &Path) {
            let status = std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("spawn mkfifo");
            assert!(status.success(), "mkfifo failed for {}", path.display());
        }

        let outer = tempfile::tempdir().expect("tempdir");
        let wd = outer.path().join("paper");
        std::fs::create_dir(&wd).expect("mkdir paper");
        let wd_str = wd.to_string_lossy().into_owned();

        let escape = outer.path().join("escape.tex");
        std::fs::write(&escape, "\\section{Secret}\n").expect("write escape.tex");
        let main_tex = wd.join("main.tex");
        std::fs::write(
            &main_tex,
            "\\documentclass{article}\n\\begin{document}\n\\section{Intro}\n\\end{document}\n",
        )
        .expect("write main.tex");

        // Reject traversal and absolute escape in both `root` and `file`.
        for bad in ["../escape.tex", "/etc/passwd"] {
            let root_err = section_page_map_from_dir(&json!({
                "workdir": wd_str,
                "root": bad,
                "synctex_raw": "",
            }))
            .expect_err(&format!("root={bad} must be rejected"));
            assert_eq!(root_err.code(), Some("source_path"));

            let file_err = section_page_map_from_dir(&json!({
                "workdir": wd_str,
                "root": "main.tex",
                "file": bad,
                "synctex_raw": "",
            }))
            .expect_err(&format!("file={bad} must be rejected"));
            assert_eq!(file_err.code(), Some("source_path"));
        }

        // Reject in-root and out-of-root symlinks and FIFO for `.tex`.
        let in_link = wd.join("in_link.tex");
        std::os::unix::fs::symlink(&main_tex, &in_link).expect("symlink in_link");
        let out_link = wd.join("out_link.tex");
        std::os::unix::fs::symlink(&escape, &out_link).expect("symlink out_link");
        for sym in ["in_link.tex", "out_link.tex"] {
            let root_err = section_page_map_from_dir(&json!({
                "workdir": wd_str,
                "root": sym,
                "synctex_raw": "",
            }))
            .expect_err(&format!("root symlink {sym} must be rejected"));
            assert_eq!(root_err.code(), Some("source_path"));

            let file_err = section_page_map_from_dir(&json!({
                "workdir": wd_str,
                "root": "main.tex",
                "file": sym,
                "synctex_raw": "",
            }))
            .expect_err(&format!("file symlink {sym} must be rejected"));
            assert_eq!(file_err.code(), Some("source_path"));
        }

        let fifo_tex = wd.join("fifo.tex");
        mkfifo(&fifo_tex);
        let wd_clone = wd_str.clone();
        let fifo_root_err = finish_within("section_page_map root=fifo.tex", move || {
            section_page_map_from_dir(&json!({
                "workdir": wd_clone,
                "root": "fifo.tex",
                "synctex_raw": "",
            }))
        })
        .expect_err("root fifo.tex must be rejected");
        assert_eq!(fifo_root_err.code(), Some("source_path"));

        let wd_clone = wd_str.clone();
        let fifo_file_err = finish_within("section_page_map file=fifo.tex", move || {
            section_page_map_from_dir(&json!({
                "workdir": wd_clone,
                "root": "main.tex",
                "file": "fifo.tex",
                "synctex_raw": "",
            }))
        })
        .expect_err("file fifo.tex must be rejected");
        assert_eq!(fifo_file_err.code(), Some("source_path"));

        // Symlink `.log` must not be read (page count stays null, not 42).
        let secret_log = outer.path().join("secret.log");
        std::fs::write(
            &secret_log,
            "Output written on main.pdf (42 pages, 12345 bytes).\n",
        )
        .expect("write secret.log");
        let main_log = wd.join("main.log");
        std::os::unix::fs::symlink(&secret_log, &main_log).expect("symlink main.log");
        let res_sym_log = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": "main.tex",
            "synctex_raw": "",
        }))
        .expect("valid main.tex with symlink main.log succeeds without reading symlink");
        assert_eq!(res_sym_log["report"]["pages"], Value::Null);
        assert_eq!(res_sym_log["report"]["sections"][0]["title"], "Intro");

        // FIFO `.log` must not block and yields null pages.
        std::fs::remove_file(&main_log).expect("rm main.log");
        mkfifo(&main_log);
        let wd_clone = wd_str.clone();
        let res_fifo_log = finish_within("section_page_map main.log=fifo", move || {
            section_page_map_from_dir(&json!({
                "workdir": wd_clone,
                "root": "main.tex",
                "synctex_raw": "",
            }))
        })
        .expect("valid main.tex with FIFO main.log succeeds without blocking");
        assert_eq!(res_fifo_log["report"]["pages"], Value::Null);

        // Regular `.log` works as expected.
        std::fs::remove_file(&main_log).expect("rm fifo main.log");
        std::fs::write(
            &main_log,
            "Output written on main.pdf (7 pages, 9999 bytes).\n",
        )
        .expect("write main.log");
        let res_ok = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": "main.tex",
            "synctex_raw": "",
        }))
        .expect("valid regular main.tex + main.log");
        assert_eq!(res_ok["report"]["pages"], 7);

        // scan_tex_sources_dir_inner skips FIFO without blocking.
        let wd_path = wd.clone();
        let (scanned_tex, _) = finish_within("scan_tex_sources_dir_inner(fifo)", move || {
            scan_tex_sources_dir_inner(&wd_path, 1024 * 1024)
        })
        .expect("scan succeeds");
        assert_eq!(scanned_tex.len(), 1);
        assert_eq!(scanned_tex[0].0, "main.tex");

        // find_compile_root_in_dir ignores symlink-only root.
        let sym_only = outer.path().join("sym_only");
        std::fs::create_dir(&sym_only).expect("mkdir sym_only");
        std::os::unix::fs::symlink(&main_tex, sym_only.join("main.tex")).expect("symlink main");
        let found =
            find_compile_root_in_dir(&sym_only.to_string_lossy()).expect("find_compile_root");
        assert_eq!(found["found"], false);

        // read_pdf_mediabox_pt rejects symlink and FIFO PDF without blocking.
        let real_pdf = outer.path().join("fig.pdf");
        std::fs::write(&real_pdf, b"%PDF-1.4\n/MediaBox [0 0 200 100]\n%%EOF\n")
            .expect("write fig.pdf");
        assert_eq!(read_pdf_mediabox_pt(&real_pdf), Some((200.0, 100.0)));
        let link_pdf = wd.join("fig_link.pdf");
        std::os::unix::fs::symlink(&real_pdf, &link_pdf).expect("symlink fig.pdf");
        assert_eq!(read_pdf_mediabox_pt(&link_pdf), None);
        let fifo_pdf = wd.join("fig_fifo.pdf");
        mkfifo(&fifo_pdf);
        let fifo_pdf_clone = fifo_pdf.clone();
        assert_eq!(
            finish_within("read_pdf_mediabox_pt(fifo)", move || {
                read_pdf_mediabox_pt(&fifo_pdf_clone)
            }),
            None
        );
    }

    #[test]
    #[ignore = "opt-in read-only check when TOFU_PAPER_BBOX_PDF is set"]
    fn inspect_local_pdf_layout() {
        let pdf = std::env::var("TOFU_PAPER_BBOX_PDF").expect("TOFU_PAPER_BBOX_PDF");
        let out = std::process::Command::new("pdftotext")
            .args(["-bbox-layout", &pdf, "-"])
            .output()
            .expect("pdftotext");
        let xml = String::from_utf8_lossy(&out.stdout);
        let rows = audit_pdf_layout_from_bbox_xml(&xml);
        eprintln!("PDF LAYOUT {} -> {} findings:", pdf, rows.len());
        for r in &rows {
            eprintln!("  - {}", r);
        }
    }
}
