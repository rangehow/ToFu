//! Pure-Rust read/grep/find formatting, command construction, symbol extraction,
//! gitignore pattern loading/matching, directory scanning, and fallback search
//! walkers (`lib/project_mod/read_tools.py`).

use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::error::ProjectResult;
use crate::glob_match::ProjectGlob;
use crate::shlex_compat;

const WITHHELD_LIST_MAX: usize = 8;

const GREP_TRUNCATION_MARKERS: &[&str] = &[
    "\u{2026} (",
    "\u{2026} [truncated \u{2014} batch budget exceeded]",
    "more searches skipped \u{2014} batch budget exceeded]",
    "[partial results \u{2014} grep timed out after ",
];

fn symbol_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(?:(?:def|class|async\s+def)\s+(\w+)|([A-Z][A-Z_0-9]{2,})\s*=|(?:function|const|let|var)\s+(\w+)|(?:export\s+(?:default\s+)?(?:function|class|const))\s+(\w+))",
        )
        .expect("symbol regex")
    })
}

fn rg_match_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[^\x00]*\x00)?\d+:").expect("rg match line"))
}

fn record_match_line_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+):").expect("record line num"))
}

fn backend_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:rg|grep): ").expect("backend prefix"))
}

pub fn extract_symbols(text: &str, ext: &str, max_symbols: usize) -> String {
    if !matches!(ext, ".py" | ".js" | ".ts" | ".jsx" | ".tsx" | ".mjs") {
        return String::new();
    }
    let mut symbols: Vec<String> = Vec::new();
    for caps in symbol_re().captures_iter(text) {
        let name = caps
            .get(1)
            .or_else(|| caps.get(2))
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
            .map(|m| m.as_str());
        if let Some(n) = name {
            if !n.is_empty() && !symbols.iter().any(|s| s == n) {
                symbols.push(n.to_owned());
                if symbols.len() >= max_symbols {
                    break;
                }
            }
        }
    }
    if symbols.is_empty() {
        return String::new();
    }
    let mut sym_str = symbols.join(", ");
    if symbols.len() >= max_symbols {
        sym_str.push_str(", \u{2026}");
    }
    format!("  Symbols: {sym_str}\n")
}

pub fn normalize_line_range(
    start_line: Option<i64>,
    end_line: Option<i64>,
) -> (Option<i64>, Option<i64>, bool) {
    match (start_line, end_line) {
        (Some(s), Some(e)) if s > e => (Some(e), Some(s), true),
        (s, e) => (s, e, false),
    }
}

pub fn format_glob_rejection(field: &str, glob: &str, error: &str) -> String {
    format!(
        "Invalid pattern: `{field}` glob '{glob}': {error}.\nNothing was searched. Globs use ripgrep syntax: `*`, `?`, `[abc]`, `\\` escapes and `{{a,b}}` alternatives, e.g. `*.{{ts,js}}`."
    )
}

pub fn format_backend_rejection(stderr: &str, backend: &str) -> String {
    let lines: Vec<String> = stderr
        .trim()
        .lines()
        .map(|line| backend_prefix_re().replace(line, "").into_owned())
        .collect();
    let mut detail = lines.join("\n");
    if detail.chars().count() > 1000 {
        let prefix: String = detail.chars().take(1000).collect();
        detail = format!("{prefix}\u{2026}");
    }
    let hint = if backend == "rg" {
        "`pattern` is a Rust regex: escape ( ) [ ] { } . * + ? | ^ $ \\ with a backslash to match them literally; `include` is a glob such as `*.py`."
    } else {
        "This fallback runs GNU grep basic regular expressions, where `(` is literal and `\\(` opens a group."
    };
    format!("Invalid pattern: {detail}\nNothing was searched. {hint}")
}

pub fn parse_display_match(stripped: &str) -> (Option<String>, Option<usize>) {
    let (path, rest) = match stripped.split_once('\0') {
        Some((p, r)) => (p, r),
        None => ("", stripped),
    };
    if let Some(caps) = record_match_line_num_re().captures(rest) {
        if let Some(line) = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok()) {
            return (Some(path.to_owned()), Some(line));
        }
    }
    (None, None)
}

fn merge_file_stats(
    target: &mut BTreeMap<String, [usize; 3]>,
    path: String,
    count: usize,
    lo: usize,
    hi: usize,
) {
    match target.get_mut(&path) {
        None => {
            target.insert(path, [count, lo, hi]);
        }
        Some(stats) => {
            stats[0] += count;
            if lo > 0 {
                stats[1] = if stats[1] > 0 { stats[1].min(lo) } else { lo };
            }
            if hi > 0 {
                stats[2] = stats[2].max(hi);
            }
        }
    }
}

pub fn group_grep_lines(rel_lines: &[String]) -> Vec<String> {
    let mut grouped = Vec::with_capacity(rel_lines.len());
    let mut current: Option<String> = None;
    for line in rel_lines {
        if let Some((path, rest)) = line.split_once('\0') {
            if current.as_deref() != Some(path) {
                grouped.push(path.to_owned());
                current = Some(path.to_owned());
            }
            grouped.push(rest.to_owned());
        } else {
            grouped.push(line.clone());
            if line == "--" {
                current = None;
            }
        }
    }
    grouped
}

#[derive(Debug, Clone, Default)]
pub struct WithheldInfo {
    pub limit_hit: bool,
    pub total: usize,
    pub files: Vec<(String, usize, usize, usize)>,
    pub capped: bool,
}

impl WithheldInfo {
    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let limit_hit = obj
            .get("limit_hit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let total = obj.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
        let capped = obj.get("capped").and_then(Value::as_bool).unwrap_or(false);
        let files = obj
            .get("files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|row| {
                        let a = row.as_array()?;
                        Some((
                            a.first()?.as_str()?.to_owned(),
                            a.get(1)?.as_u64()? as usize,
                            a.get(2)?.as_u64()? as usize,
                            a.get(3)?.as_u64()? as usize,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            limit_hit,
            total,
            files,
            capped,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "limit_hit": self.limit_hit,
            "total": self.total,
            "files": self.files.iter().map(|(p, c, lo, hi)| json!([p, c, lo, hi])).collect::<Vec<_>>(),
            "capped": self.capped,
        })
    }
}

pub fn merge_withheld(
    base_w: Option<WithheldInfo>,
    extra: Option<WithheldInfo>,
) -> Option<WithheldInfo> {
    match (base_w, extra) {
        (None, e) => e,
        (b, None) => b,
        (Some(b), Some(e)) => {
            let mut files: BTreeMap<String, [usize; 3]> = BTreeMap::new();
            for (p, c, lo, hi) in b.files.into_iter().chain(e.files) {
                merge_file_stats(&mut files, p, c, lo, hi);
            }
            let mut ranked: Vec<(String, usize, usize, usize)> = files
                .into_iter()
                .map(|(p, s)| (p, s[0], s[1], s[2]))
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Some(WithheldInfo {
                limit_hit: true,
                total: b.total + e.total,
                files: ranked,
                capped: b.capped || e.capped,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_withheld(
    shown: usize,
    fired: &str,
    max_total_chars: usize,
    last_lineno: usize,
    unshown_files: &BTreeMap<String, [usize; 3]>,
    unshown_total: usize,
    withheld: Option<&WithheldInfo>,
    base: &str,
) -> Vec<String> {
    let eng_total = withheld.map(|w| w.total).unwrap_or(0);
    let eng_capped = withheld.map(|w| w.capped).unwrap_or(false);
    let bp = format!("{base}/");
    let mut merged: BTreeMap<String, [usize; 3]> = BTreeMap::new();
    for (p, s) in unshown_files {
        merge_file_stats(&mut merged, p.clone(), s[0], s[1], s[2]);
    }
    if let Some(w) = withheld {
        for (p, c, lo, hi) in &w.files {
            let rel = p.strip_prefix(&bp).unwrap_or(p.as_str()).to_owned();
            merge_file_stats(&mut merged, rel, *c, *lo, *hi);
        }
    }
    let total_more = unshown_total + eng_total;
    if total_more > 0 {
        let mut ranked: Vec<(String, [usize; 3])> = merged.into_iter().collect();
        ranked.sort_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(&b.0)));
        let rest_len = ranked.len().saturating_sub(WITHHELD_LIST_MAX);
        let mut parts: Vec<String> = Vec::new();
        for (path, stats) in ranked.iter().take(WITHHELD_LIST_MAX) {
            let mut entry = if !path.is_empty() {
                format!("{path} ({}", stats[0])
            } else {
                format!("this file ({}", stats[0])
            };
            if stats[2] > 0 {
                if stats[1] == stats[2] {
                    entry.push_str(&format!(", line {}", stats[1]));
                } else {
                    entry.push_str(&format!(", lines {}\u{2013}{}", stats[1], stats[2]));
                }
            }
            entry.push(')');
            parts.push(entry);
        }
        if rest_len > 0 {
            parts.push(format!("+{rest_len} more files"));
        }
        let ge = if eng_capped { "+" } else { "" };
        let lead = if fired == "chars" {
            format!("\u{2026} ({shown} shown at {max_total_chars}-char limit")
        } else {
            format!("\u{2026} ({shown} shown")
        };
        let line1 = format!(
            "{lead} \u{2014} {total_more}{ge} more matches: {})",
            parts.join("; ")
        );
        let line2 = if ranked.len() == 1 && last_lineno > 0 {
            format!("[page with from_line={}]", last_lineno + 1)
        } else {
            "[narrow with path= or include=; page within one file with from_line=N]".to_owned()
        };
        return vec![line1, line2];
    }
    vec![
        format!(
            "\u{2026} ({shown} shown \u{2014} stopped at the match cap; more matches may exist)"
        ),
        "[narrow with path= or include=; page within one file with from_line=N]".to_owned(),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn format_grep_output(
    base: &str,
    raw_output: &str,
    pattern: &str,
    include: Option<&str>,
    ctx_n: usize,
    cap: usize,
    count_only: bool,
    withheld: Option<&WithheldInfo>,
    from_line: Option<usize>,
) -> String {
    let output = raw_output.trim();
    if output.is_empty() {
        let mut hint = format!("No matches found for: {pattern}");
        if let Some(inc) = include.filter(|s| !s.is_empty()) {
            hint.push_str(&format!(" in {inc}"));
        }
        if let Some(fl) = from_line.filter(|&v| v > 1) {
            hint.push_str(&format!(
                " at line {fl} or later; earlier lines may still hold matches"
            ));
        }
        if pattern.contains('\\') || pattern.contains(".*") || pattern.contains('|') {
            hint.push_str(
                "\nHint: pattern looks like complex regex. Try a simpler literal substring instead.",
            );
        } else {
            hint.push_str(
                "\nHint: try a shorter/broader substring, or check spelling. Search is case-insensitive.",
            );
        }
        return hint;
    }

    if count_only {
        let mut total: i64 = 0;
        for line in output.split('\n') {
            let last_part = line.rsplit(':').next().unwrap_or("");
            if let Ok(n) = last_part.parse::<i64>() {
                total += n;
            }
        }
        let mut hdr = format!("grep \"{pattern}\"");
        if let Some(inc) = include.filter(|s| !s.is_empty()) {
            hdr.push_str(&format!(" ({inc})"));
        }
        return format!("{hdr} \u{2014} {total} matches (count only)");
    }

    let lines: Vec<&str> = output.split('\n').collect();
    let mut rel_lines: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut fired = "";
    let mut total_chars = 0usize;
    let max_line_len = 300usize;
    let max_total_chars = if ctx_n > 0 { 20000usize } else { 12000usize };
    let bp = format!("{base}/");
    let mut match_count = 0usize;
    let mut last_lineno = 0usize;
    let mut cut = lines.len();

    for (idx, line) in lines.iter().enumerate() {
        let stripped_ref = line.strip_prefix(&bp).unwrap_or(line);
        let is_match = rg_match_line_re().is_match(stripped_ref);
        if is_match {
            if match_count >= cap {
                truncated = true;
                fired = "cap";
                cut = idx;
                break;
            }
            match_count += 1;
            let (_, lineno) = parse_display_match(stripped_ref);
            if let Some(ln) = lineno.filter(|&v| v > 0) {
                last_lineno = ln;
            }
        }
        let stripped = if stripped_ref.chars().count() > max_line_len {
            let prefix: String = stripped_ref.chars().take(max_line_len).collect();
            format!("{prefix}  \u{2026}(truncated)")
        } else {
            stripped_ref.to_owned()
        };
        total_chars += stripped.chars().count() + 1;
        if total_chars > max_total_chars {
            truncated = true;
            fired = "chars";
            cut = idx;
            break;
        }
        rel_lines.push(stripped);
    }

    let mut rel_lines = group_grep_lines(&rel_lines);
    if truncated {
        let mut unshown_files: BTreeMap<String, [usize; 3]> = BTreeMap::new();
        let mut unshown_total = 0usize;
        for line in &lines[cut..] {
            let stripped_ref = line.strip_prefix(&bp).unwrap_or(line);
            if !rg_match_line_re().is_match(stripped_ref) {
                continue;
            }
            let (path_opt, lineno) = parse_display_match(stripped_ref);
            unshown_total += 1;
            if let Some(path) = path_opt {
                let ln = lineno.unwrap_or(0);
                merge_file_stats(&mut unshown_files, path, 1, ln, ln);
            }
        }
        rel_lines.extend(render_withheld(
            match_count,
            fired,
            max_total_chars,
            last_lineno,
            &unshown_files,
            unshown_total,
            withheld,
            base,
        ));
    } else if withheld.map(|w| w.limit_hit).unwrap_or(false) {
        let empty = BTreeMap::new();
        rel_lines.extend(render_withheld(
            match_count,
            "cap",
            max_total_chars,
            last_lineno,
            &empty,
            0,
            withheld,
            base,
        ));
    }

    let mut hdr = format!("grep \"{pattern}\"");
    if let Some(inc) = include.filter(|s| !s.is_empty()) {
        hdr.push_str(&format!(" ({inc})"));
    }
    if let Some(fl) = from_line.filter(|&v| v > 1) {
        hdr.push_str(&format!(" (from line {fl})"));
    }
    hdr.push_str(&format!(" \u{2014} {match_count} matches:\n\n"));
    format!("{hdr}{}", rel_lines.join("\n"))
}

pub fn grep_result_was_truncated(result: &str) -> bool {
    GREP_TRUNCATION_MARKERS.iter().any(|m| result.contains(m))
}

pub fn load_gitignore_dirs(gitignore_path: &str, ignore_dirs: &[String]) -> Vec<String> {
    let ignore_set: HashSet<&str> = ignore_dirs.iter().map(String::as_str).collect();
    let Ok(bytes) = fs::read(gitignore_path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut dirs = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let line = line.trim_start_matches('/');
        if line.contains('*') || line.contains('?') {
            continue;
        }
        let name = line.trim_end_matches('/');
        if name.contains('/') || name.is_empty() || ignore_set.contains(name) {
            continue;
        }
        dirs.push(name.to_owned());
    }
    dirs
}

pub fn load_gitignore_patterns(base: &str, ignore_rule_files: &[String]) -> Vec<(String, bool)> {
    let mut patterns = Vec::new();
    for rule_file in ignore_rule_files {
        let path = Path::new(base).join(rule_file);
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for raw_line in text.lines() {
            let mut line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let negated = if let Some(rest) = line.strip_prefix('!') {
                line = rest;
                true
            } else {
                false
            };
            line = line.trim_start_matches('/');
            patterns.push((line.to_owned(), negated));
        }
    }
    patterns
}

pub fn gitignore_match(rel_path: &str, is_dir: bool, patterns: &[(String, bool)]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let mut ignored = false;
    let basename = shlex_compat::posix_basename(rel_path);
    for (raw_pat, negated) in patterns {
        let mut pat = raw_pat.as_str();
        if pat.ends_with('/') {
            if !is_dir {
                continue;
            }
            pat = pat.trim_end_matches('/');
        }
        let matched = if !pat.contains('/') {
            shlex_compat::fnmatchcase(basename, pat)
        } else {
            shlex_compat::fnmatchcase(rel_path, pat)
                || shlex_compat::fnmatchcase(rel_path, &format!("**/{pat}"))
        };
        if matched {
            ignored = !*negated;
        }
    }
    ignored
}

pub fn build_rg_cmd(
    base: &str,
    target: &str,
    pattern: &str,
    include: Option<&str>,
    ctx_n: usize,
    count_only: bool,
    ignore_dirs: &[String],
) -> Vec<String> {
    let mut cmd: Vec<String> = if count_only {
        vec![
            "rg".into(),
            "-ci".into(),
            "--color=never".into(),
            "--no-heading".into(),
        ]
    } else {
        vec![
            "rg".into(),
            "-ni".into(),
            "--null".into(),
            "--color=never".into(),
            "--no-heading".into(),
        ]
    };
    cmd.push("--hidden".into());
    cmd.push("--no-messages".into());
    let mut sorted_dirs = ignore_dirs.to_vec();
    sorted_dirs.sort();
    for d in sorted_dirs {
        cmd.push("-g".into());
        cmd.push(format!("!{d}/"));
    }
    if !base.is_empty() {
        let gi = Path::new(base).join(".gitignore");
        let git_dir = Path::new(base).join(".git");
        if gi.is_file() && !git_dir.is_dir() {
            cmd.push("--ignore-file".into());
            cmd.push(gi.to_string_lossy().into_owned());
        }
    }
    if let Some(inc) = include.filter(|s| !s.is_empty()) {
        cmd.push("--iglob".into());
        cmd.push(inc.to_owned());
    }
    if ctx_n > 0 && !count_only {
        cmd.push("-C".into());
        cmd.push(ctx_n.to_string());
    }
    cmd.push("--".into());
    cmd.push(pattern.to_owned());
    cmd.push(target.to_owned());
    cmd
}

#[allow(clippy::too_many_arguments)]
pub fn build_grep_cmd(
    base: &str,
    target: &str,
    pattern: &str,
    include: Option<&str>,
    ctx_n: usize,
    count_only: bool,
    ignore_dirs: &[String],
    argv_budget: usize,
    ignore_rule_files: &[String],
) -> ProjectResult<Option<Vec<String>>> {
    let mut cmd: Vec<String> = if count_only {
        vec![
            "grep".into(),
            "-rciE".into(),
            "--color=never".into(),
            "-I".into(),
        ]
    } else {
        vec![
            "grep".into(),
            "-rniE".into(),
            "--null".into(),
            "--color=never".into(),
            "-I".into(),
        ]
    };
    cmd.push("--no-messages".into());
    let target_norm = shlex_compat::posix_normpath(target);
    let target_name = shlex_compat::posix_basename(&target_norm);
    let mut excluded = ignore_dirs.to_vec();
    excluded.sort();
    if !base.is_empty() {
        for rule_file in ignore_rule_files {
            let rp = Path::new(base).join(rule_file);
            if rp.is_file() {
                let extra = load_gitignore_dirs(&rp.to_string_lossy(), ignore_dirs);
                excluded.extend(extra);
            }
        }
    }
    for d in excluded {
        if d != target_name {
            cmd.push("--exclude-dir".into());
            cmd.push(d);
        }
    }
    if let Some(inc) = include.filter(|s| !s.is_empty()) {
        let compiled = ProjectGlob::compile(inc, false)?;
        let Some(includes) = compiled.grep_includes(argv_budget) else {
            return Ok(None);
        };
        for g in includes {
            cmd.push(format!("--include={g}"));
        }
    }
    if ctx_n > 0 && !count_only {
        cmd.push("-C".into());
        cmd.push(ctx_n.to_string());
    }
    cmd.push("--".into());
    cmd.push(pattern.to_owned());
    cmd.push(target.to_owned());
    Ok(Some(cmd))
}

pub fn format_grep_circuit_open(
    base_abs: &str,
    target_abs: &str,
    include: Option<&str>,
    remaining_seconds: f64,
) -> String {
    let trimmed_base = base_abs.trim_end_matches('/');
    let display_target = if target_abs == base_abs {
        ".".to_owned()
    } else if let Some(rest) = target_abs.strip_prefix(&format!("{trimmed_base}/")) {
        rest.to_owned()
    } else {
        target_abs.to_owned()
    };
    let retry_seconds = ((remaining_seconds + 0.999) as i64).max(1);
    let include_note = match include.filter(|s| !s.is_empty()) {
        Some(inc) => format!(" with include='{inc}'"),
        None => String::new(),
    };
    format!(
        "Grep scan skipped for \"{display_target}\"{include_note}: an equivalent full-directory scan already timed out, so this owner-scoped resource circuit remains open for up to {retry_seconds}s. Search a narrower subdirectory or use a different include glob now; otherwise retry after the cooldown. No filesystem scan was dispatched for this request."
    )
}

#[allow(clippy::too_many_arguments)]
pub fn scan_directory_entries(
    target: &str,
    show_hidden: bool,
    include_dir_stat: bool,
    respect_project_ignores: bool,
    include_non_regular: bool,
    ignore_dirs: &[String],
    scan_limit: usize,
    entry_limit: usize,
) -> Result<(Vec<Value>, bool, usize), String> {
    let ignore_set: HashSet<&str> = ignore_dirs.iter().map(String::as_str).collect();
    let rd = fs::read_dir(target).map_err(|e| e.to_string())?;
    let mut rows: Vec<(bool, String, String, Value)> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for entry_res in rd {
        if scanned >= scan_limit {
            truncated = true;
            break;
        }
        scanned += 1;
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let ft = meta.file_type();
        let is_symlink = ft.is_symlink();
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        if respect_project_ignores && is_dir && ignore_set.contains(name.as_str()) {
            continue;
        }
        if !is_dir && !is_file && !include_non_regular {
            continue;
        }
        let (size, modified) = if is_file || include_dir_stat || include_non_regular {
            let sz = if is_dir {
                Value::Null
            } else {
                json!(meta.size())
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| json!(d.as_secs_f64()))
                .unwrap_or(Value::Null);
            (sz, mtime)
        } else {
            (Value::Null, Value::Null)
        };
        let lower = name.to_lowercase();
        let path_str = entry.path().to_string_lossy().into_owned();
        let row = json!({
            "name": name,
            "path": path_str,
            "is_dir": is_dir,
            "is_file": is_file,
            "is_symlink": is_symlink,
            "size": size,
            "modified": modified,
        });
        rows.push((!is_dir, lower, name, row));
    }
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    if rows.len() > entry_limit {
        rows.truncate(entry_limit);
        truncated = true;
    }
    Ok((rows.into_iter().map(|r| r.3).collect(), truncated, scanned))
}

fn rel_to_base(path: &Path, base: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(base) {
        let s = rel.to_string_lossy().into_owned();
        if s.is_empty() {
            ".".to_owned()
        } else {
            s
        }
    } else {
        path.to_string_lossy().into_owned()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn fallback_grep(
    base: &str,
    target: &str,
    pattern: &str,
    include: Option<&str>,
    cap: usize,
    count_only: bool,
    from_line: Option<usize>,
    timeout_s: f64,
    ignore_dirs: &[String],
    ignore_files: &[String],
    binary_exts: &[String],
    ignore_rule_files: &[String],
) -> ProjectResult<String> {
    let capability_note = "[limited Python fallback: rg is unavailable and GNU grep is missing or cannot apply this include glob; supports case-insensitive Python regex, one include glob, and text files only]\n";
    let regex = match RegexBuilder::new(pattern).case_insensitive(true).build() {
        Ok(r) => r,
        Err(e) => return Ok(format!("{capability_note}Invalid pattern: {e}")),
    };
    let include_glob = match include.filter(|s| !s.is_empty()) {
        Some(inc) => Some(ProjectGlob::compile(inc, false)?),
        None => None,
    };
    let gi_patterns = load_gitignore_patterns(base, ignore_rule_files);
    let ignore_dir_set: HashSet<&str> = ignore_dirs.iter().map(String::as_str).collect();
    let ignore_file_set: HashSet<&str> = ignore_files.iter().map(String::as_str).collect();
    let binary_ext_set: HashSet<String> =
        binary_exts.iter().map(|e| e.to_ascii_lowercase()).collect();

    let base_path = Path::new(base);
    let mut stack = vec![Path::new(target).to_path_buf()];
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    let mut match_count = 0usize;
    let mut matches: Vec<String> = Vec::new();
    let mut timed_out = false;

    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        let mut files = Vec::new();
        for entry_res in rd.flatten() {
            let path = entry_res.path();
            let name = entry_res.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry_res.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if ignore_dir_set.contains(name.as_str()) {
                    continue;
                }
                let d_rel = rel_to_base(&path, base_path);
                if !gi_patterns.is_empty() && gitignore_match(&d_rel, true, &gi_patterns) {
                    continue;
                }
                subdirs.push(path);
            } else if ft.is_file() {
                files.push((name, path));
            }
        }
        subdirs.reverse();
        stack.extend(subdirs);

        for (fname, fp) in files {
            if let Some(ref g) = include_glob {
                let candidate = if g.name_only {
                    fname.clone()
                } else {
                    rel_to_base(&fp, base_path)
                };
                if !g.matches(&candidate) {
                    continue;
                }
            }
            let ext = Path::new(&fname)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();
            if ignore_file_set.contains(fname.as_str()) || binary_ext_set.contains(&ext) {
                continue;
            }
            let f_rel = rel_to_base(&fp, base_path);
            if !gi_patterns.is_empty() && gitignore_match(&f_rel, false, &gi_patterns) {
                continue;
            }
            let Ok(bytes) = fs::read(&fp) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            for (idx, line) in text.lines().enumerate() {
                let lineno = idx + 1;
                if let Some(fl) = from_line {
                    if lineno < fl {
                        continue;
                    }
                }
                if regex.is_match(line) {
                    match_count += 1;
                    if !count_only {
                        matches.push(format!("{f_rel}:{lineno}:{}", line.trim_end()));
                        if matches.len() >= cap {
                            break;
                        }
                    }
                }
            }
            if !count_only && matches.len() >= cap {
                break;
            }
        }
        if !count_only && matches.len() >= cap {
            break;
        }
        if Instant::now() > deadline {
            timed_out = true;
            break;
        }
    }

    if timed_out && !count_only {
        matches.push(format!(
            "[grep timed out after {}s - try a more specific path or pattern]",
            timeout_s as i64
        ));
    }
    if count_only {
        let mut hdr = format!("grep \"{pattern}\"");
        if let Some(inc) = include.filter(|s| !s.is_empty()) {
            hdr.push_str(&format!(" ({inc})"));
        }
        return Ok(format!(
            "{capability_note}{hdr} \u{2014} {match_count} matches (count only)"
        ));
    }
    if matches.is_empty() {
        return Ok(format!("{capability_note}No matches found for: {pattern}"));
    }
    let max_line_len = 300usize;
    let max_total_chars = 12000usize;
    let mut truncated = Vec::new();
    let mut total = 0usize;
    for m in &matches {
        let rendered = if m.chars().count() > max_line_len {
            let prefix: String = m.chars().take(max_line_len).collect();
            format!("{prefix}  \u{2026}(truncated)")
        } else {
            m.clone()
        };
        total += rendered.chars().count() + 1;
        if total > max_total_chars {
            truncated.push(format!(
                "\u{2026} (output truncated at {max_total_chars} chars)"
            ));
            break;
        }
        truncated.push(rendered);
    }
    Ok(format!(
        "{capability_note}grep results ({} matches):\n\n{}",
        matches.len(),
        truncated.join("\n")
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn fallback_find(
    target: &str,
    base: &str,
    pattern: &str,
    cap: usize,
    case_sensitive: bool,
    respect_project_ignores: bool,
    shell_glob: bool,
    timeout_s: f64,
    ignore_dirs: &[String],
    ignore_rule_files: &[String],
) -> ProjectResult<Vec<Value>> {
    let gi_patterns = if respect_project_ignores {
        load_gitignore_patterns(base, ignore_rule_files)
    } else {
        Vec::new()
    };
    let ignore_dir_set: HashSet<&str> = ignore_dirs.iter().map(String::as_str).collect();
    let compiled_glob = if shell_glob {
        None
    } else {
        Some(ProjectGlob::compile(pattern, case_sensitive)?)
    };
    let cmp_pat = if case_sensitive {
        pattern.to_owned()
    } else {
        pattern.to_lowercase()
    };

    let base_path = Path::new(base);
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    let mut matches: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    let mut error_notices = 0usize;
    let mut stack = vec![Path::new(target).to_path_buf()];

    while let Some(root) = stack.pop() {
        let mut child_dirs = Vec::new();
        match fs::read_dir(&root) {
            Ok(rd) => {
                for entry_res in rd.flatten() {
                    scanned += 1;
                    if scanned % 256 == 0 && Instant::now() > deadline {
                        matches.push(json!([
                            null,
                            format!(
                                "[search timed out after {}s - try a more specific path]",
                                timeout_s as i64
                            )
                        ]));
                        return Ok(matches);
                    }
                    let path = entry_res.path();
                    let name = entry_res.file_name().to_string_lossy().into_owned();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    let ft = meta.file_type();
                    if ft.is_dir() {
                        if respect_project_ignores && ignore_dir_set.contains(name.as_str()) {
                            continue;
                        }
                        let rel = rel_to_base(&path, base_path);
                        if !gi_patterns.is_empty() && gitignore_match(&rel, true, &gi_patterns) {
                            continue;
                        }
                        child_dirs.push(path);
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }
                    let selected = if let Some(ref g) = compiled_glob {
                        let cand = if g.name_only {
                            name.clone()
                        } else {
                            rel_to_base(&path, base_path)
                        };
                        g.matches(&cand)
                    } else {
                        let cand = if case_sensitive {
                            name.clone()
                        } else {
                            name.to_lowercase()
                        };
                        shlex_compat::fnmatchcase(&cand, &cmp_pat)
                    };
                    if !selected {
                        continue;
                    }
                    let rel = rel_to_base(&path, base_path);
                    if !gi_patterns.is_empty() && gitignore_match(&rel, false, &gi_patterns) {
                        continue;
                    }
                    matches.push(json!([rel, meta.size()]));
                    if matches.len() >= cap {
                        return Ok(matches);
                    }
                }
            }
            Err(exc) => {
                if error_notices < 8 {
                    error_notices += 1;
                    let rel = rel_to_base(&root, base_path);
                    matches.push(json!([null, format!("[unable to scan {rel}: {exc}]")]));
                }
            }
        }
        child_dirs.reverse();
        stack.extend(child_dirs);
        if Instant::now() > deadline {
            matches.push(json!([
                null,
                format!(
                    "[search timed out after {}s - try a more specific path]",
                    timeout_s as i64
                )
            ]));
            return Ok(matches);
        }
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_and_grep_formatting() {
        let syms = extract_symbols(
            "def foo():\n    pass\nclass Bar:\n    pass\nMAX_VAL = 1\n",
            ".py",
            20,
        );
        assert_eq!(syms, "  Symbols: foo, Bar, MAX_VAL\n");
        let grouped = group_grep_lines(&[
            "a.py\x001:hello".into(),
            "a.py\x002:world".into(),
            "--".into(),
            "a.py\x0010:again".into(),
        ]);
        assert_eq!(
            grouped,
            vec!["a.py", "1:hello", "2:world", "--", "a.py", "10:again"]
        );
        assert!(grep_result_was_truncated("x \u{2026} (5 shown)"));
    }
}
