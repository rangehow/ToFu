//! Template conformance gate (ports `lib/longform/documents/conformance.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{py_repr_str, py_repr_str_list, py_repr_value, sha256_hex};
use crate::longform::latex_scan::{blank_latex_comments, iter_section_headings, py_casefold};
use crate::longform::venue::{edition, known_style_hashes};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const BODY_END_MACRO: &str = "TofuConformanceBodyEnd";
pub const PROBE_FILE_SUFFIX: &str = ".tofulayout";
pub const LAYOUT_KEYS: [&str; 18] = [
    "paperwidth",
    "paperheight",
    "textwidth",
    "textheight",
    "columnwidth",
    "columnsep",
    "oddsidemargin",
    "evensidemargin",
    "topmargin",
    "headheight",
    "headsep",
    "footskip",
    "hoffset",
    "voffset",
    "fontsize",
    "baselineskip",
    "fontfamily",
    "twocolumn",
];

pub fn probe_pretex() -> String {
    let mut s = String::from(
        r"\makeatletter\newwrite\tofu@probe\newif\iftofu@pastbody\AddToHook{cmd/@endfloatbox/before}{\iftofu@pastbody\else\immediate\write\tofu@probe{bodyfloat;}\write\tofu@probe{bodyfloatpage=\the\ReadonlyShipoutCounter;}\fi}\def\tofu@dump#1{\immediate\write\tofu@probe{#1",
    );
    for key in LAYOUT_KEYS {
        s.push(' ');
        s.push_str(key);
        s.push('=');
        match key {
            "fontsize" => s.push_str(r"\f@size"),
            "fontfamily" => s.push_str(r"\f@family"),
            "twocolumn" => s.push_str(r"\if@twocolumn 1\else 0\fi"),
            other => {
                s.push_str(r"\the\");
                s.push_str(other);
            }
        }
        s.push(';');
    }
    for name in [
        "main",
        "eandd",
        "position",
        "creativeai",
        "education",
        "workshop",
    ] {
        s.push_str(" track-");
        s.push_str(name);
        s.push_str(r"=\@ifundefined{if@");
        s.push_str(name);
        s.push_str(r"}{unknown}{\csname if@");
        s.push_str(name);
        s.push_str(r"\endcsname 1\else 0\fi};");
    }
    s.push_str(r"}}\AddToHook{begindocument/end}{\immediate\openout\tofu@probe=\jobname");
    s.push_str(PROBE_FILE_SUFFIX);
    s.push_str(r"\relax\tofu@dump{begin}}\AddToHook{enddocument/afterlastpage}{\tofu@dump{end}\immediate\closeout\tofu@probe}\protected\def\TofuConformanceBodyEnd{\global\tofu@pastbodytrue\write\tofu@probe{bodyend=\the\ReadonlyShipoutCounter;}}\makeatother");
    s
}

fn re_input() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:input|include)\s*\{([^}]+)\}").unwrap())
}

fn re_page_break() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"\\(?:clearpage|cleardoublepage|newpage|pagebreak)(?![A-Za-z@])").unwrap()
    })
}

fn re_option_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[ \t\r\n]*\[").unwrap())
}

fn re_float_begin_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\\begin\s*\{(?:figure|table)\*?\}").unwrap())
}

fn re_ws_float_begin_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\\begin\s*\{(?:figure|table)\*?\}").unwrap())
}

fn re_fontsize() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\fontsize\s*\{[^}]*\}\s*\{[^}]*\}\s*\\selectfont").unwrap())
}

fn re_latex_cmd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[A-Za-z]+\*?").unwrap())
}

fn re_non_word_amp() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^0-9A-Za-z&]+").unwrap())
}

fn re_email() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+").unwrap())
}

fn re_anon_email() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)anon|example|domain\.com|email\.com").unwrap())
}

fn re_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://[^\s{}<>\\]+").unwrap())
}

fn re_risky_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)github\.com/[^/]+/|gitlab\.com/[^/]+/|[^/]+\.github\.io/|dropbox\.com/")
            .unwrap()
    })
}

fn re_ack() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^acknowledge?ments?$").unwrap())
}

fn re_bodyfloatpage() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^bodyfloatpage=(\d+);$").unwrap())
}

fn re_blg_style() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"The style file: (\S+)").unwrap())
}

fn re_used_packages() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:usepackage|RequirePackage)(?:\[[^\]]*\])?\{([^}]*)\}").unwrap()
    })
}

fn re_xelatex_hint() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\usepackage(?:\[[^\]]*\])?\{fontspec\}|!TEX program\s*=\s*xelatex").unwrap()
    })
}

fn body_end_pattern(exempt: &[String]) -> Regex {
    let mut parts = vec![
        r"\\bibliography\{".to_string(),
        r"\\begin\{thebibliography\}".to_string(),
        r"\\appendix\b".to_string(),
        r"\\printbibliography".to_string(),
    ];
    for title in exempt {
        parts.push(format!(
            r"(?i:\\(?:sub){{0,2}}section\*?\{{\s*{}\s*\}})",
            regex::escape(title)
        ));
    }
    Regex::new(&parts.join("|")).unwrap()
}

pub fn break_end_chars(text: &str, m_start_char: usize, m_end_char: usize) -> Option<usize> {
    let char_to_byte = |ci: usize| -> usize {
        if ci == 0 {
            0
        } else {
            text.char_indices()
                .nth(ci)
                .map(|(b, _)| b)
                .unwrap_or(text.len())
        }
    };
    let b_start = char_to_byte(m_start_char);
    let b_end = char_to_byte(m_end_char);
    if b_start > b_end || b_end > text.len() {
        return None;
    }
    break_end(text, b_start, b_end).map(|b| text[..b].chars().count())
}

fn break_end(text: &str, m_start: usize, m_end: usize) -> Option<usize> {
    if &text[m_start..m_end] != r"\pagebreak" {
        return Some(m_end);
    }
    let Some(opt) = re_option_start().find(&text[m_end..]) else {
        return Some(m_end);
    };
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut pos = m_end + opt.end() - 1;
    while pos < bytes.len() {
        let ch = bytes[pos];
        if ch == b'\\' && pos + 1 < bytes.len() {
            let next_len = text[pos + 1..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            pos += 1 + next_len;
            continue;
        }
        if ch == b'{' {
            depth += 1;
        } else if ch == b'}' {
            if depth == 0 {
                return None;
            }
            depth -= 1;
        } else if ch == b']' && depth == 0 {
            return Some(pos + 1);
        }
        pos += 1;
    }
    None
}

fn canonical_path_inside(root: &Path, candidate: &Path) -> bool {
    let Ok(r_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let Ok(r_cand) = std::fs::canonicalize(candidate) else {
        return false;
    };
    r_cand.starts_with(&r_root)
}

fn resolve_confined(root: &Path, base: &Path, name: &str) -> ResearchResult<Option<PathBuf>> {
    for candidate in [base.join(name), root.join(name)] {
        let with_tex = PathBuf::from(format!("{}.tex", candidate.to_string_lossy()));
        for path in [candidate, with_tex] {
            if path.is_file() {
                if !canonical_path_inside(root, &path) {
                    return Err(ResearchError::value_error(format!(
                        "input {} escapes the scratch build; read-only audit refuses external TeX inputs",
                        py_repr_str(name)
                    )));
                }
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

fn read_lossy(path: &Path) -> ResearchResult<String> {
    let bytes = std::fs::read(path).map_err(|e| ResearchError::runtime_error(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn mark_body_end_in_tree(root: &Path, main: &str, exempt: &[String]) -> ResearchResult<String> {
    let main_path = root.join(main);
    if !canonical_path_inside(root, &main_path) {
        return Err(ResearchError::value_error(
            "main must be inside the scratch build",
        ));
    }
    let pattern = body_end_pattern(exempt);
    let mut last: Option<(PathBuf, usize)> = None;
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut ambiguous_tail = false;

    #[allow(clippy::too_many_arguments)]
    fn walk(
        path: &Path,
        root: &Path,
        main_path: &Path,
        pattern: &Regex,
        seen: &mut HashSet<PathBuf>,
        last: &mut Option<(PathBuf, usize)>,
        ambiguous_tail: &mut bool,
    ) -> ResearchResult<bool> {
        if seen.contains(path) {
            return Ok(false);
        }
        seen.insert(path.to_path_buf());
        let raw = read_lossy(path)?;
        let masked = blank_latex_comments(&raw);
        let mut pos = if path == main_path {
            masked
                .find(r"\begin{document}")
                .map(|p| p + r"\begin{document}".len())
                .unwrap_or(0)
        } else {
            0
        };
        loop {
            let end = pattern
                .find(&masked[pos..])
                .map(|m| (pos + m.start(), pos + m.end()));
            let include = re_input().captures(&masked[pos..]).map(|c| {
                let m = c.get(0).unwrap();
                (pos + m.start(), pos + m.end(), c[1].trim().to_string())
            });
            let stop = match (end, &include) {
                (Some((es, _)), Some((is, _, _))) => es.min(*is),
                (Some((es, _)), None) => es,
                (None, Some((is, _, _))) => *is,
                (None, None) => masked.len(),
            };
            let segment = masked[pos..stop].trim_end();
            if !segment.trim().is_empty() {
                let mut breaks: Vec<(usize, usize)> = Vec::new();
                let mut bpos = 0usize;
                while bpos <= segment.len() {
                    match re_page_break().find_from_pos(segment, bpos) {
                        Ok(Some(m)) => {
                            breaks.push((m.start(), m.end()));
                            bpos = m.end().max(bpos + 1);
                        }
                        _ => break,
                    }
                }
                if let Some(&(bs, be)) = breaks.last() {
                    let bend = break_end(segment, bs, be);
                    let tail = bend.map(|i| segment[i..].trim_start()).unwrap_or("");
                    *ambiguous_tail = bend.is_none()
                        || ((tail.is_empty() || tail.starts_with(['\\', '{', '}']))
                            && !re_float_begin_start().is_match(tail));
                } else if !segment.trim_start().starts_with(['\\', '{', '}'])
                    || re_ws_float_begin_start().is_match(segment)
                {
                    *ambiguous_tail = false;
                }
                // Note: convert masked byte offset back to raw char offset -> raw byte offset
                let char_off = masked[..pos + segment.len()].chars().count();
                let raw_byte_off = raw
                    .char_indices()
                    .nth(char_off)
                    .map(|(i, _)| i)
                    .unwrap_or(raw.len());
                *last = Some((path.to_path_buf(), raw_byte_off));
            }
            if let Some((es, _)) = end {
                if include.as_ref().is_none_or(|(is, _, _)| es <= *is) {
                    return Ok(true);
                }
            }
            let Some((_, ie, target_name)) = include else {
                return Ok(false);
            };
            let parent = path.parent().unwrap_or(root);
            if let Some(target) = resolve_confined(root, parent, &target_name)? {
                if walk(
                    &target,
                    root,
                    main_path,
                    pattern,
                    seen,
                    last,
                    ambiguous_tail,
                )? {
                    return Ok(true);
                }
            }
            pos = ie;
        }
    }

    let found = walk(
        &main_path,
        root,
        &main_path,
        &pattern,
        &mut seen,
        &mut last,
        &mut ambiguous_tail,
    )?;
    if !found {
        let main_raw = read_lossy(&main_path)?;
        let masked = blank_latex_comments(&main_raw);
        if let Some(at) = masked.rfind(r"\end{document}") {
            if at > 0 {
                let char_at = masked[..at].chars().count();
                let raw_at = main_raw
                    .char_indices()
                    .nth(char_at)
                    .map(|(i, _)| i)
                    .unwrap_or(main_raw.len());
                let trimmed = main_raw[..raw_at].trim_end();
                last = Some((main_path.clone(), trimmed.len()));
            }
        }
    }
    if last.is_none() || ambiguous_tail {
        return Ok(String::new());
    }
    let (path, byte_offset) = last.unwrap();
    let raw = read_lossy(&path)?;
    let char_offset = raw[..byte_offset].chars().count();
    let updated = format!(
        "{}\\{}{{}}{}",
        &raw[..byte_offset],
        BODY_END_MACRO,
        &raw[byte_offset..]
    );
    std::fs::write(&path, updated.as_bytes())
        .map_err(|e| ResearchError::runtime_error(e.to_string()))?;
    let rel = path
        .strip_prefix(root)
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(format!("{rel}:{char_offset}"))
}

fn override_rules() -> &'static Vec<(FancyRegex, &'static str)> {
    static RULES: OnceLock<Vec<(FancyRegex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            (
                FancyRegex::new(r"\\usepackage(?:\[(?![^\]]*\bpass\b)[^\]]*\])?\{[^}]*\bgeometry\b[^}]*\}").unwrap(),
                "loads geometry (changes the kit's margins)",
            ),
            (
                FancyRegex::new(r"\\(?:new)?geometry\s*\{").unwrap(),
                "sets page geometry",
            ),
            (
                FancyRegex::new(r"\\(?:setlength|addtolength)\s*\{?\s*\\(textwidth|textheight|oddsidemargin|evensidemargin|topmargin|headheight|headsep|footskip|columnsep|hoffset|voffset|paperwidth|paperheight|baselineskip|topskip|parskip|abovedisplayskip|belowdisplayskip|abovedisplayshortskip|belowdisplayshortskip|abovecaptionskip|belowcaptionskip|textfloatsep|floatsep|intextsep|dbltextfloatsep|dblfloatsep)\b").unwrap(),
                "changes a kit dimension",
            ),
            (
                FancyRegex::new(r"\\(?:textwidth|textheight|oddsidemargin|evensidemargin|topmargin|columnsep|baselineskip|textfloatsep|floatsep|intextsep)\s*=?\s*-?[\d.]+\s*(?:pt|in|cm|mm|em)").unwrap(),
                "assigns a kit dimension",
            ),
            (
                FancyRegex::new(r"\\linespread\s*\{").unwrap(),
                "changes line spacing",
            ),
            (
                FancyRegex::new(r"\\(?:renewcommand\s*\{?\s*|def\s*)\\baselinestretch").unwrap(),
                "changes line spacing",
            ),
            (
                FancyRegex::new(r"\\renewcommand\s*\{?\s*\\(?:normalsize|small|footnotesize)\b").unwrap(),
                "redefines a kit font size",
            ),
            (
                FancyRegex::new(r"\\usepackage(?:\[[^\]]*\])?\{[^}]*\b(savetrees|fullpage|setspace|titlesec|layout|vmargin|anysize|typearea)\b[^}]*\}").unwrap(),
                "loads a layout-changing package",
            ),
            (
                FancyRegex::new(r"\\titlespacing\b").unwrap(),
                "changes heading spacing",
            ),
            (
                FancyRegex::new(r"\\documentclass\s*\[[^\]]*\b(?:9|11|12)pt\b").unwrap(),
                "changes the class font size",
            ),
        ]
    })
}

pub fn layout_overrides(
    text: &str,
    allowed: &[String],
    body_end_char: Option<usize>,
) -> Vec<String> {
    let mut found = Vec::new();
    let preamble_end = text.find(r"\begin{document}");
    let body_end_byte = body_end_char.map(|c| {
        text.char_indices()
            .nth(c)
            .map(|(i, _)| i)
            .unwrap_or(text.len())
    });
    for (pat, why) in override_rules() {
        let mut pos = 0usize;
        while pos <= text.len() {
            let Ok(Some(m)) = pat.find_from_pos(text, pos) else {
                break;
            };
            let snippet = m.as_str();
            let is_allowed = allowed
                .iter()
                .any(|ok| snippet.starts_with(ok.as_str()) || ok.starts_with(snippet));
            if !is_allowed {
                let line = text[..m.start()].bytes().filter(|&b| b == b'\n').count() + 1;
                let where_ = if preamble_end.is_none() || m.start() < preamble_end.unwrap() {
                    "preamble"
                } else if body_end_byte.is_some_and(|be| m.start() >= be) {
                    "after the page-limited body"
                } else {
                    "body"
                };
                found.push(format!(
                    "{why}: {} (expanded source line {line}, {where_})",
                    py_repr_str(snippet)
                ));
            }
            pos = m.end().max(pos + 1);
        }
    }
    let preamble = preamble_end.map(|e| &text[..e]).unwrap_or(text);
    for m in re_fontsize().find_iter(preamble) {
        found.push(format!(
            "sets the body font size: {} (preamble)",
            py_repr_str(m.as_str())
        ));
    }
    found
}

fn norm_words(text: &str) -> String {
    let stripped = re_latex_cmd().replace_all(text, " ");
    let clean = re_non_word_amp().replace_all(&stripped, " ");
    py_casefold(&clean)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn headings(text: &str) -> Vec<String> {
    iter_section_headings(text)
        .into_iter()
        .map(|(_, _, t)| t.trim().to_string())
        .collect()
}

pub fn loaded_paths(fls: &Path) -> Vec<PathBuf> {
    let Ok(raw) = read_lossy(fls) else {
        return Vec::new();
    };
    let mut pwd = fls.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let mut files: Vec<PathBuf> = Vec::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("PWD ") {
            pwd = PathBuf::from(rest.trim());
        } else if let Some(rest) = line.strip_prefix("INPUT ") {
            let p = PathBuf::from(rest.trim());
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "sty" || ext == "cls" {
                let abs = if p.is_absolute() { p } else { pwd.join(p) };
                let resolved = std::fs::canonicalize(&abs).unwrap_or(abs);
                if !files.contains(&resolved) {
                    files.push(resolved);
                }
            }
        }
    }
    files
}

pub fn loaded_files(fls: &Path) -> HashMap<String, PathBuf> {
    let mut files = HashMap::new();
    for path in loaded_paths(fls) {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            files.entry(name.to_string()).or_insert(path);
        }
    }
    files
}

fn sha_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| sha256_hex(&b))
}

pub fn parse_probe(text: &str) -> Value {
    let mut out = Map::new();
    let mut bodyend_count = 0i64;
    let mut bodyfloat_count = 0i64;
    let mut bodyfloat_pages: Vec<Value> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with("begin ") || line.starts_with("end ") {
            if let Some((phase, rest)) = line.split_once(' ') {
                let mut m = Map::new();
                for item in rest.split(';') {
                    if let Some((k, v)) = item.trim().split_once('=') {
                        m.insert(k.to_string(), Value::String(v.to_string()));
                    }
                }
                out.insert(phase.to_string(), Value::Object(m));
            }
        } else if let Some(rest) = line.strip_prefix("bodyend=") {
            if let Ok(n) = rest.trim_end_matches(';').parse::<i64>() {
                out.insert("bodyend".into(), json!(n));
                bodyend_count += 1;
                out.insert("bodyend_count".into(), json!(bodyend_count));
            }
        } else if line == "bodyfloat;" {
            bodyfloat_count += 1;
            out.insert("bodyfloat_count".into(), json!(bodyfloat_count));
        } else if let Some(caps) = re_bodyfloatpage().captures(line) {
            if let Ok(n) = caps[1].parse::<i64>() {
                bodyfloat_pages.push(json!(n));
            }
        }
    }
    if !bodyfloat_pages.is_empty() {
        out.insert("bodyfloat_pages".into(), Value::Array(bodyfloat_pages));
    }
    Value::Object(out)
}

fn row_obj(check: &str, ok: bool, detail: String, status: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("check".into(), Value::String(check.to_string()));
    m.insert("ok".into(), Value::Bool(ok));
    m.insert("detail".into(), Value::String(detail));
    if let Some(st) = status {
        m.insert("status".into(), Value::String(st.to_string()));
    }
    Value::Object(m)
}

fn identity_tokens(identities: &[String]) -> Vec<String> {
    identities
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && !matches!(
                    py_casefold(s).as_str(),
                    "anonymous" | "anonymous authors" | "anon"
                )
        })
        .collect()
}

pub fn anonymity_rows(
    ed: &Value,
    pdf_text: &str,
    pdf_author: &str,
    source: &str,
    identities: &[String],
) -> Vec<Value> {
    let rule = ed.get("anonymity").and_then(Value::as_object);
    let mut rows = Vec::new();
    let flat = py_casefold(&pdf_text.split_whitespace().collect::<Vec<_>>().join(" "));

    if let Some(markers) = rule
        .and_then(|r| r.get("pdf_markers"))
        .and_then(Value::as_array)
    {
        let marker_strs: Vec<String> = markers
            .iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect();
        if !marker_strs.is_empty() {
            let hit = marker_strs.iter().any(|m| {
                let mf = py_casefold(&m.split_whitespace().collect::<Vec<_>>().join(" "));
                flat.contains(&mf)
            });
            let detail = if hit {
                format!(
                    "the anonymous author block {} is printed",
                    py_repr_str_list(&marker_strs)
                )
            } else {
                format!(
                    "the template's anonymous author block ({}) is not in the PDF: the build is not in the review mode or replaced the author block",
                    marker_strs.join(" / ")
                )
            };
            rows.push(row_obj("anonymity.author-block", hit, detail, None));
        }
    }

    let id_tokens = identity_tokens(identities);
    let named: Vec<String> = id_tokens
        .iter()
        .filter(|n| flat.contains(&py_casefold(n)))
        .cloned()
        .collect();
    rows.push(row_obj(
        "anonymity.identities",
        named.is_empty(),
        if named.is_empty() {
            "no listed identity appears in the PDF".to_string()
        } else {
            format!("identifying names in the PDF: {}", py_repr_str_list(&named))
        },
        None,
    ));

    let emails_set: BTreeSet<String> = re_email()
        .find_iter(pdf_text)
        .map(|m| m.as_str().to_string())
        .filter(|m| !re_anon_email().is_match(m))
        .collect();
    let emails: Vec<String> = emails_set.into_iter().collect();
    rows.push(row_obj(
        "anonymity.emails",
        emails.is_empty(),
        if emails.is_empty() {
            "no e-mail address".to_string()
        } else {
            format!("e-mail addresses in the PDF: {}", py_repr_str_list(&emails))
        },
        None,
    ));

    let urls_set: BTreeSet<String> = re_url()
        .find_iter(source)
        .map(|m| m.as_str().to_string())
        .collect();
    let urls: Vec<String> = urls_set.into_iter().collect();
    let compact_ids: Vec<String> = id_tokens
        .iter()
        .map(|n| norm_words(n).replace(' ', ""))
        .collect();
    let risky: Vec<String> = urls
        .iter()
        .filter(|u| {
            let cu = norm_words(u).replace(' ', "");
            re_risky_url().is_match(u)
                || compact_ids
                    .iter()
                    .any(|cid| !cid.is_empty() && cu.contains(cid))
        })
        .cloned()
        .collect();
    let matched: Vec<String> = risky
        .iter()
        .filter(|u| {
            let cu = norm_words(u).replace(' ', "");
            compact_ids
                .iter()
                .any(|cid| !cid.is_empty() && cu.contains(cid))
        })
        .cloned()
        .collect();
    let (url_detail, url_status) = if !matched.is_empty() {
        (
            format!(
                "URL matches a listed identity: {}",
                py_repr_str_list(&matched)
            ),
            "identity_match",
        )
    } else if !risky.is_empty() {
        (
            format!(
                "manual review required (not a proven identity leak): {}",
                py_repr_str_list(&risky)
            ),
            "manual_review",
        )
    } else {
        (
            "no detected personal/project URL; semantic anonymity still needs review".to_string(),
            "pass",
        )
    };
    rows.push(row_obj(
        "anonymity.urls",
        risky.is_empty(),
        url_detail,
        Some(url_status),
    ));

    let author = pdf_author.trim();
    let meta_ok = author.is_empty() || py_casefold(author).contains("anonymous");
    rows.push(row_obj(
        "anonymity.pdf-metadata",
        meta_ok,
        if author.is_empty() {
            "PDF /Author metadata empty".to_string()
        } else {
            format!("PDF /Author metadata is {}", py_repr_str(author))
        },
        None,
    ));

    if rule
        .and_then(|r| r.get("forbid_acknowledgements"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let acks: Vec<String> = headings(source)
            .into_iter()
            .filter(|h| re_ack().is_match(&norm_words(h).replace(' ', "")))
            .collect();
        rows.push(row_obj(
            "anonymity.acknowledgements",
            acks.is_empty(),
            if acks.is_empty() {
                "no acknowledgements section".to_string()
            } else {
                format!(
                    "acknowledgements in a submission: {}",
                    py_repr_str_list(&acks)
                )
            },
            None,
        ));
    }
    rows
}

pub fn required_rows(ed: &Value, source: &str, stage: &str, track: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut present: HashMap<String, String> = HashMap::new();
    let mut present_order: Vec<(String, String)> = Vec::new();
    for h in headings(source) {
        let key = norm_words(&h);
        present.insert(key.clone(), h.clone());
        present_order.push((key, h));
    }
    let Some(reqs) = ed.get("required_sections").and_then(Value::as_array) else {
        return rows;
    };
    for req in reqs {
        let Some(ro) = req.as_object() else {
            continue;
        };
        let stages_ok = match ro.get("stages").and_then(Value::as_array) {
            Some(st) if !st.is_empty() => st.iter().any(|v| v.as_str() == Some(stage)),
            _ => matches!(stage, "submission" | "rebuttal" | "camera_ready"),
        };
        if !stages_ok {
            continue;
        }
        if let Some(tracks) = ro.get("tracks").and_then(Value::as_array) {
            if !tracks.is_empty() && !tracks.iter().any(|v| v.as_str() == Some(track)) {
                continue;
            }
        }
        let heading = ro.get("heading").and_then(Value::as_str).unwrap_or("");
        let mut names = vec![heading.to_string()];
        if let Some(alts) = ro.get("alternatives").and_then(Value::as_array) {
            for a in alts {
                if let Some(s) = a.as_str() {
                    names.push(s.to_string());
                }
            }
        }
        let hit = names
            .iter()
            .find_map(|n| present.get(&norm_words(n)).cloned());
        let check_name = format!("required-sections.{heading}");
        if let Some(h) = hit {
            let after = source.find(&h).map(|i| &source[i..]).unwrap_or(source);
            let todo: Vec<String> = ro
                .get("todo_markers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|m| after.contains(m))
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let detail = if todo.is_empty() {
                format!("{} present", py_repr_str(&h))
            } else {
                format!(
                    "{} present but unanswered {} remain",
                    py_repr_str(&h),
                    py_repr_str_list(&todo)
                )
            };
            rows.push(row_obj(&check_name, todo.is_empty(), detail, None));
            continue;
        }
        let wanted: HashSet<String> = names
            .iter()
            .flat_map(|n| {
                norm_words(n)
                    .split_whitespace()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|w| !matches!(w.as_str(), "statement" | "section" | "the" | "and" | "of"))
            .collect();
        // Match Python dict iteration order of `present`
        let mut seen_keys = HashSet::new();
        let mut near = Vec::new();
        for (k, _) in &present_order {
            if seen_keys.insert(k.clone()) {
                let h = &present[k];
                if k.split_whitespace().any(|w| wanted.contains(w)) {
                    near.push(h.clone());
                }
            }
        }
        let names_disp = names
            .iter()
            .map(|n| py_repr_str(n))
            .collect::<Vec<_>>()
            .join(" / ");
        let url = ro
            .get("source")
            .and_then(|s| s.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut detail = format!("required section {names_disp} is missing ({url})");
        if !near.is_empty() {
            detail.push_str(&format!(
                "; similar headings found: {} (use the official words)",
                py_repr_str_list(&near)
            ));
        }
        rows.push(row_obj(&check_name, false, detail, None));
    }
    rows
}

pub fn template_rows(ed: &Value, fls: &Path, build: &Path, catalogue: &Value) -> Vec<Value> {
    if !fls.is_file() {
        return vec![row_obj(
            "template.official-files",
            false,
            "no LaTeX recorder file (.fls): the loaded style files cannot be verified".to_string(),
            None,
        )];
    }
    let loaded = loaded_files(fls);
    let owned: HashSet<String> = ed
        .get("owned_files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let main_file = ed
        .get("main_style_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conf = ed.get("conference").and_then(Value::as_str).unwrap_or("");
    let eid = ed.get("id").and_then(Value::as_str).unwrap_or("");
    let venue = ed.get("venue").and_then(Value::as_str).unwrap_or("");
    let empty_files = Map::new();
    let ed_files = ed
        .get("files")
        .and_then(Value::as_object)
        .unwrap_or(&empty_files);

    let mut problems: Vec<String> = Vec::new();
    if !loaded.contains_key(main_file) {
        problems.push(format!("{main_file} (the {conf} style) was not loaded"));
    }
    for path in loaded_paths(fls) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if owned.contains(name) && path.is_file() {
            let pin = ed_files.get(name).and_then(Value::as_str).unwrap_or("");
            if sha_file(&path).as_deref() != Some(pin) && loaded.get(name) != Some(&path) {
                problems.push(format!(
                    "{name}: second loaded path {} differs from the pin",
                    path.display()
                ));
            }
        }
    }
    let mut owned_loaded: Vec<&String> = owned.iter().filter(|k| loaded.contains_key(*k)).collect();
    owned_loaded.sort();
    for leaf in owned_loaded {
        let path = &loaded[leaf];
        let pin = ed_files.get(leaf).and_then(Value::as_str).unwrap_or("");
        if !path.is_file() {
            problems.push(format!(
                "{leaf}: loaded file {} no longer exists",
                path.display()
            ));
        } else if let Some(got) = sha_file(path) {
            if got != pin {
                problems.push(format!(
                    "{leaf} differs from the official {conf} file (sha256 {}, pinned {}): modified or another year's copy",
                    &got[..12.min(got.len())],
                    &pin[..12.min(pin.len())]
                ));
            }
        }
    }
    let build_canon = std::fs::canonicalize(build).unwrap_or_else(|_| build.to_path_buf());
    for (leaf, pin_val) in ed_files {
        let pin = pin_val.as_str().unwrap_or("");
        if !owned.contains(leaf) {
            if let Some(path) = loaded.get(leaf) {
                if path.is_file()
                    && path.starts_with(&build_canon)
                    && sha_file(path).as_deref() != Some(pin)
                {
                    problems.push(format!(
                        "{leaf} (shipped in the official kit) was modified in the paper"
                    ));
                }
            }
        }
    }
    let index = known_style_hashes(catalogue);
    let style_re = ed
        .get("style_pattern")
        .and_then(Value::as_str)
        .and_then(|p| Regex::new(&format!("^(?:{p})$")).ok());
    let mut loaded_sorted: Vec<(&String, &PathBuf)> = loaded.iter().collect();
    loaded_sorted.sort_by(|a, b| a.0.cmp(b.0));
    for (leaf, path) in loaded_sorted {
        if owned.contains(leaf) || !path.is_file() {
            continue;
        }
        let digest = sha_file(path).unwrap_or_default();
        let others: Vec<String> = index
            .get(&digest)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|&e| {
                        e != eid
                            && edition(e, catalogue)
                                .ok()
                                .and_then(|r| {
                                    r.get("venue").and_then(Value::as_str).map(|v| v == venue)
                                })
                                .unwrap_or(false)
                    })
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let stem = Path::new(leaf)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !others.is_empty() && !ed_files.contains_key(leaf) {
            problems.push(format!(
                "{leaf} is the {} template file, not {conf}'s",
                others[0]
            ));
        } else if style_re.as_ref().is_some_and(|re| re.is_match(stem)) {
            problems.push(format!(
                "{leaf} is another edition's style file; {conf} requires {main_file}"
            ));
        }
    }
    let blg = fls.with_extension("blg");
    if blg.is_file() {
        if let Ok(blg_txt) = read_lossy(&blg) {
            if let Some(caps) = re_blg_style().captures(&blg_txt) {
                let bst = &caps[1];
                let bst_path = build.join(bst);
                let bst_stem = Path::new(bst)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if owned.contains(bst)
                    && bst_path.is_file()
                    && sha_file(&bst_path).as_deref() != ed_files.get(bst).and_then(Value::as_str)
                {
                    problems.push(format!("{bst} differs from the official {conf} file"));
                } else if !owned.contains(bst)
                    && style_re.as_ref().is_some_and(|re| re.is_match(bst_stem))
                {
                    problems.push(format!("{bst} is another edition's bibliography style"));
                }
            }
        }
    }
    let ok = problems.is_empty();
    let detail = if ok {
        format!("{main_file} and every loaded venue file match the {conf} pins")
    } else {
        problems.join("; ")
    };
    vec![row_obj("template.official-files", ok, detail, None)]
}

pub fn layout_row(ed: &Value, probe: &Value) -> Value {
    let want = ed.get("layout").and_then(Value::as_object);
    if !probe
        .get("begin")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
    {
        return row_obj(
            "template.layout",
            false,
            "the layout probe produced no measurement".to_string(),
            None,
        );
    }
    let mut diffs = Vec::new();
    for phase in ["begin", "end"] {
        if let Some(wphase) = want.and_then(|w| w.get(phase)).and_then(Value::as_object) {
            for (key, value) in wphase {
                if phase == "end" && (key == "twocolumn" || key == "columnwidth") {
                    continue;
                }
                let got = probe.get(phase).and_then(|p| p.get(key));
                if got != Some(value) {
                    let got_disp = match got {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => "None".to_string(),
                    };
                    let val_disp = match value {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    diffs.push(format!(
                        "{key} at document {phase} is {got_disp}, the official sample has {val_disp}"
                    ));
                }
            }
        }
    }
    let ok = diffs.is_empty();
    row_obj(
        "template.layout",
        ok,
        if ok {
            "page size, text block, margins, columns and body font equal the official sample's"
                .to_string()
        } else {
            diffs.join("; ")
        },
        None,
    )
}

pub fn style_options(ed: &Value, source: &str) -> BTreeSet<String> {
    let main_file = ed
        .get("main_style_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stem = Path::new(main_file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let pat = format!(
        r"\\(?:usepackage|documentclass)\s*\[([^\]]*)\]\s*\{{[^}}]*\b{}\b[^}}]*\}}",
        regex::escape(stem)
    );
    let mut opts = BTreeSet::new();
    if let Ok(re) = Regex::new(&pat) {
        for caps in re.captures_iter(source) {
            for raw in caps[1].split(',') {
                let o = raw.trim();
                if !o.is_empty() {
                    opts.insert(o.split('=').next().unwrap_or("").to_string());
                }
            }
        }
    }
    opts
}

pub fn track_row(ed: &Value, source: &str, track: &str) -> Value {
    let tracks = ed.get("tracks").and_then(Value::as_object);
    let has_tracks = tracks.is_some_and(|t| !t.is_empty());
    let option = tracks
        .and_then(|t| t.get(track))
        .and_then(|r| r.get("option"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let all_track_opts: HashSet<String> = tracks
        .map(|t| {
            t.values()
                .filter_map(|r| {
                    r.get("option")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    let selected: Vec<String> = style_options(ed, source)
        .into_iter()
        .filter(|o| all_track_opts.contains(o))
        .collect();
    let expected: Vec<String> = option.map(|o| vec![o.to_string()]).unwrap_or_default();
    let default_track = ed.get("default_track").and_then(Value::as_str);
    let ok = if has_tracks {
        selected == expected || (selected.is_empty() && default_track == Some(track))
    } else {
        true
    };
    row_obj(
        "template.track-source",
        ok,
        format!(
            "requested track {}, loaded track options {}; expected {}",
            py_repr_str(track),
            py_repr_str_list(&selected),
            py_repr_str_list(&expected)
        ),
        None,
    )
}

pub fn compiled_track_row(probe: &Value, track: &str) -> Value {
    let names = [
        "main",
        "eandd",
        "position",
        "creativeai",
        "education",
        "workshop",
    ];
    let mut expected = Map::new();
    for name in names {
        expected.insert(
            name.to_string(),
            Value::String(if name == track || name == "main" {
                "1".to_string()
            } else {
                "0".to_string()
            }),
        );
    }
    let mut flags = Map::new();
    let mut all_ok = true;
    for phase in ["begin", "end"] {
        let mut pmap = Map::new();
        for name in names {
            let v = probe
                .get(phase)
                .and_then(|p| p.get(format!("track-{name}")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            pmap.insert(name.to_string(), Value::String(v));
        }
        if pmap != expected {
            all_ok = false;
        }
        flags.insert(phase.to_string(), Value::Object(pmap));
    }
    let flags_val = Value::Object(flags);
    let exp_val = Value::Object(expected);
    row_obj(
        "template.track",
        all_ok,
        format!(
            "effective compiled track flags {}; requested {}, expected {}",
            py_repr_value(&flags_val),
            py_repr_str(track),
            py_repr_value(&exp_val)
        ),
        None,
    )
}

pub fn mode_row(ed: &Value, source: &str, stage: &str) -> Value {
    let mode = ed
        .get("modes")
        .and_then(|m| m.get(stage))
        .and_then(Value::as_object);
    let options = style_options(ed, source);
    let mut problems = Vec::new();
    if let Some(mo) = mode {
        if let Some(forb) = mo.get("forbidden_options").and_then(Value::as_array) {
            for opt in forb.iter().filter_map(Value::as_str) {
                if options.contains(opt) {
                    problems.push(format!("option [{opt}] is not allowed for a {stage} build"));
                }
            }
        }
        if let Some(req) = mo.get("required_options").and_then(Value::as_array) {
            for opt in req.iter().filter_map(Value::as_str) {
                if !options.contains(opt) {
                    problems.push(format!("option [{opt}] is required for a {stage} build"));
                }
            }
        }
        if let Some(fcmds) = mo.get("forbidden_commands").and_then(Value::as_array) {
            for cmd in fcmds.iter().filter_map(Value::as_str) {
                let pat = format!(r"{}(?![A-Za-z])", regex::escape(cmd));
                if FancyRegex::new(&pat)
                    .ok()
                    .and_then(|re| re.is_match(source).ok())
                    .unwrap_or(false)
                {
                    problems.push(format!("{cmd} is not allowed for a {stage} build"));
                }
            }
        }
    }
    let opts_vec: Vec<String> = options.into_iter().collect();
    let ok = problems.is_empty();
    row_obj(
        "template.mode",
        ok,
        if ok {
            format!("{stage} mode options {}", py_repr_str_list(&opts_vec))
        } else {
            problems.join("; ")
        },
        None,
    )
}

pub fn detect_engine(ed: &Value, source: &str, explicit: Option<&str>) -> String {
    if let Some(e) = explicit.filter(|s| !s.is_empty()) {
        return e.to_string();
    }
    if re_xelatex_hint().is_match(source) {
        return "xelatex".to_string();
    }
    ed.get("engine")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("pdflatex")
        .to_string()
}

pub fn forbidden_packages_row(ed: &Value, source: &str) -> Option<Value> {
    let forb: HashSet<String> = ed
        .get("forbidden_packages")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    if forb.is_empty() {
        return None;
    }
    let mut used: HashSet<String> = HashSet::new();
    for caps in re_used_packages().captures_iter(source) {
        for name in caps[1].split(',') {
            let n = name.trim();
            if !n.is_empty() {
                used.insert(n.to_string());
            }
        }
    }
    let mut banned: Vec<String> = used.intersection(&forb).cloned().collect();
    banned.sort();
    let ok = banned.is_empty();
    Some(row_obj(
        "template.forbidden-packages",
        ok,
        if ok {
            "no package the venue forbids".to_string()
        } else {
            format!("the venue forbids {}", py_repr_str_list(&banned))
        },
        None,
    ))
}

pub fn body_end_char_in_source(source: &str, exempt: &[String]) -> Option<usize> {
    let start = source.find(r"\begin{document}").unwrap_or(0);
    let pat = body_end_pattern(exempt);
    pat.find(&source[start..])
        .map(|m| source[..start + m.start()].chars().count())
}
