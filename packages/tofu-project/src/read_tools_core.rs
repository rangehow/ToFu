//! Pure-Rust read/grep/find formatting, command construction, symbol extraction,
//! gitignore pattern loading/matching, directory scanning, and fallback search
//! walkers (`packages/tofu-project/src`).

use regex::{Regex, RegexBuilder};
#[cfg(unix)]
use rustix::fs::{open, statat, AtFlags, Mode, OFlags};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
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
            if line.is_empty() {
                continue;
            }
            // Preserve a leading `/` so root-anchored rules like `/tools/` or
            // `/data/` only match at the repository root instead of swallowing
            // nested directories such as `packages/.../tools/` or `lib/.../data/`.
            patterns.push((line.to_owned(), negated));
        }
    }
    patterns
}

fn has_glob_meta(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// Match a `.gitignore` path pattern (containing `/` or anchored to root)
/// against a normalized relative path (`a/b/c`).
///
/// Follows `gitignore(5)`: single `*`, `?`, and `[...]` do NOT cross `/`,
/// while `**` matches zero or more path segments (`/**/` also collapses to `/`).
fn gitignore_path_glob_match(rel: &str, pat: &str) -> bool {
    let rel_segs: Vec<&str> = rel.split('/').collect();
    let pat_segs: Vec<&str> = pat.split('/').collect();
    match_segments(&rel_segs, &pat_segs)
}

fn match_segments(rel: &[&str], pat: &[&str]) -> bool {
    let (rlen, plen) = (rel.len(), pat.len());
    let (mut ri, mut pi) = (0usize, 0usize);
    let mut dstar_pi: Option<usize> = None;
    let mut dstar_ri = 0usize;

    while ri < rlen {
        if pi < plen {
            if pat[pi] == "**" {
                while pi < plen && pat[pi] == "**" {
                    pi += 1;
                }
                dstar_pi = Some(pi);
                dstar_ri = ri;
                continue;
            }
            if shlex_compat::fnmatchcase(rel[ri], pat[pi]) {
                ri += 1;
                pi += 1;
                continue;
            }
        }
        if let Some(sp) = dstar_pi {
            dstar_ri += 1;
            ri = dstar_ri;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < plen && pat[pi] == "**" {
        pi += 1;
    }
    pi == plen
}

fn match_any_depth_exact(rel: &str, suffix: &str) -> bool {
    rel == suffix
        || (rel.len() > suffix.len()
            && rel.ends_with(suffix)
            && rel.as_bytes()[rel.len() - suffix.len() - 1] == b'/')
}

fn single_gitignore_rule_matches(rel: &str, basename: &str, is_dir: bool, raw_pat: &str) -> bool {
    let mut pat = raw_pat;
    let anchored = if let Some(rest) = pat.strip_prefix('/') {
        pat = rest;
        true
    } else {
        false
    };
    if pat.ends_with('/') {
        if !is_dir {
            return false;
        }
        pat = pat.trim_end_matches('/');
    }
    if pat.is_empty() {
        return false;
    }
    if !anchored && !pat.contains('/') {
        return shlex_compat::fnmatchcase(basename, pat);
    }
    if !anchored {
        if let Some(rest) = pat.strip_prefix("**/") {
            if !rest.contains('/') {
                return shlex_compat::fnmatchcase(basename, rest);
            }
            if !has_glob_meta(rest) {
                return match_any_depth_exact(rel, rest);
            }
            return gitignore_path_glob_match(rel, pat);
        }
    }
    if !has_glob_meta(pat) {
        return rel == pat;
    }
    gitignore_path_glob_match(rel, pat)
}

#[derive(Debug, Clone)]
enum CompiledRuleGroup {
    BasenameExactSet {
        negated: bool,
        dir_only: bool,
        names: HashSet<String>,
    },
    RootPathExactSet {
        negated: bool,
        dir_only: bool,
        paths: HashSet<String>,
    },
    BasenamePrefix {
        negated: bool,
        dir_only: bool,
        prefix: String,
    },
    BasenameSuffix {
        negated: bool,
        dir_only: bool,
        suffix: String,
    },
    BasenameGlob {
        negated: bool,
        dir_only: bool,
        pat: String,
    },
    RootDirectChildGlob {
        negated: bool,
        dir_only: bool,
        dir_prefix_slash: String,
        child_pat: String,
    },
    RootPathSubtree {
        negated: bool,
        dir_only: bool,
        dir_prefix_slash: String,
    },
    RootPathGlob {
        negated: bool,
        dir_only: bool,
        pat: String,
    },
    AnyDepthPathExact {
        negated: bool,
        dir_only: bool,
        suffix: String,
    },
    AnyDepthPathGlob {
        negated: bool,
        dir_only: bool,
        pat: String,
    },
}

impl CompiledRuleGroup {
    fn negated(&self) -> bool {
        match self {
            Self::BasenameExactSet { negated, .. }
            | Self::RootPathExactSet { negated, .. }
            | Self::BasenamePrefix { negated, .. }
            | Self::BasenameSuffix { negated, .. }
            | Self::BasenameGlob { negated, .. }
            | Self::RootDirectChildGlob { negated, .. }
            | Self::RootPathSubtree { negated, .. }
            | Self::RootPathGlob { negated, .. }
            | Self::AnyDepthPathExact { negated, .. }
            | Self::AnyDepthPathGlob { negated, .. } => *negated,
        }
    }

    fn matches(&self, rel: &str, basename: &str, is_dir: bool) -> bool {
        match self {
            Self::BasenameExactSet {
                dir_only, names, ..
            } => (!*dir_only || is_dir) && names.contains(basename),
            Self::RootPathExactSet {
                dir_only, paths, ..
            } => (!*dir_only || is_dir) && paths.contains(rel),
            Self::BasenamePrefix {
                dir_only, prefix, ..
            } => (!*dir_only || is_dir) && basename.starts_with(prefix.as_str()),
            Self::BasenameSuffix {
                dir_only, suffix, ..
            } => (!*dir_only || is_dir) && basename.ends_with(suffix.as_str()),
            Self::BasenameGlob { dir_only, pat, .. } => {
                (!*dir_only || is_dir) && shlex_compat::fnmatchcase(basename, pat)
            }
            Self::RootDirectChildGlob {
                dir_only,
                dir_prefix_slash,
                child_pat,
                ..
            } => {
                if *dir_only && !is_dir {
                    return false;
                }
                let Some(rest) = rel.strip_prefix(dir_prefix_slash.as_str()) else {
                    return false;
                };
                if rest.contains('/') {
                    return false;
                }
                child_pat == "*" || shlex_compat::fnmatchcase(rest, child_pat)
            }
            Self::RootPathSubtree {
                dir_only,
                dir_prefix_slash,
                ..
            } => (!*dir_only || is_dir) && rel.starts_with(dir_prefix_slash.as_str()),
            Self::RootPathGlob { dir_only, pat, .. } => {
                (!*dir_only || is_dir) && gitignore_path_glob_match(rel, pat)
            }
            Self::AnyDepthPathExact {
                dir_only, suffix, ..
            } => (!*dir_only || is_dir) && match_any_depth_exact(rel, suffix),
            Self::AnyDepthPathGlob { dir_only, pat, .. } => {
                (!*dir_only || is_dir) && gitignore_path_glob_match(rel, pat)
            }
        }
    }
}

/// Pre-compiled `.gitignore` matcher with O(1) exact-rule buckets and zero
/// per-file regex compilation. Preserves exact last-match-wins `gitignore(5)`
/// semantics via reverse group evaluation.
#[derive(Debug, Clone, Default)]
pub struct CompiledGitignore {
    groups: Vec<CompiledRuleGroup>,
}

impl CompiledGitignore {
    pub fn from_dir(base: &str, ignore_rule_files: &[String]) -> Self {
        let patterns = load_gitignore_patterns(base, ignore_rule_files);
        Self::from_patterns(&patterns)
    }

    pub fn from_patterns(patterns: &[(String, bool)]) -> Self {
        let mut groups: Vec<CompiledRuleGroup> = Vec::new();
        for (raw_pat, negated) in patterns {
            let negated = *negated;
            let mut pat = raw_pat.as_str();
            let anchored = if let Some(rest) = pat.strip_prefix('/') {
                pat = rest;
                true
            } else {
                false
            };
            let dir_only = if pat.ends_with('/') {
                pat = pat.trim_end_matches('/');
                true
            } else {
                false
            };
            if pat.is_empty() {
                continue;
            }
            // Case 1: unanchored basename-only rule (no `/`).
            if !anchored && !pat.contains('/') {
                Self::push_basename_rule(&mut groups, negated, dir_only, pat);
                continue;
            }
            // Case 2: `**/` prefix (any-depth rule).
            if !anchored {
                if let Some(rest) = pat.strip_prefix("**/") {
                    if !rest.contains('/') {
                        Self::push_basename_rule(&mut groups, negated, dir_only, rest);
                    } else if !has_glob_meta(rest) {
                        groups.push(CompiledRuleGroup::AnyDepthPathExact {
                            negated,
                            dir_only,
                            suffix: rest.to_owned(),
                        });
                    } else {
                        groups.push(CompiledRuleGroup::AnyDepthPathGlob {
                            negated,
                            dir_only,
                            pat: pat.to_owned(),
                        });
                    }
                    continue;
                }
            }
            // Case 3: root-anchored path rule (`/` leading or internal `/`).
            if !has_glob_meta(pat) {
                if let Some(CompiledRuleGroup::RootPathExactSet {
                    negated: prev_neg,
                    dir_only: prev_dir,
                    paths,
                }) = groups.last_mut()
                {
                    if *prev_neg == negated && *prev_dir == dir_only {
                        paths.insert(pat.to_owned());
                        continue;
                    }
                }
                let mut paths = HashSet::new();
                paths.insert(pat.to_owned());
                groups.push(CompiledRuleGroup::RootPathExactSet {
                    negated,
                    dir_only,
                    paths,
                });
                continue;
            }
            if let Some(prefix) = pat.strip_suffix("/**") {
                if !prefix.is_empty() && !has_glob_meta(prefix) {
                    groups.push(CompiledRuleGroup::RootPathSubtree {
                        negated,
                        dir_only,
                        dir_prefix_slash: format!("{prefix}/"),
                    });
                    continue;
                }
            }
            if !pat.contains('/') {
                groups.push(CompiledRuleGroup::RootDirectChildGlob {
                    negated,
                    dir_only,
                    dir_prefix_slash: String::new(),
                    child_pat: pat.to_owned(),
                });
                continue;
            }
            if let Some((dir_part, child_part)) = pat.rsplit_once('/') {
                if !dir_part.is_empty() && !has_glob_meta(dir_part) && child_part != "**" {
                    groups.push(CompiledRuleGroup::RootDirectChildGlob {
                        negated,
                        dir_only,
                        dir_prefix_slash: format!("{dir_part}/"),
                        child_pat: child_part.to_owned(),
                    });
                    continue;
                }
            }
            groups.push(CompiledRuleGroup::RootPathGlob {
                negated,
                dir_only,
                pat: pat.to_owned(),
            });
        }
        Self { groups }
    }

    fn push_basename_rule(
        groups: &mut Vec<CompiledRuleGroup>,
        negated: bool,
        dir_only: bool,
        pat: &str,
    ) {
        if !has_glob_meta(pat) {
            if let Some(CompiledRuleGroup::BasenameExactSet {
                negated: prev_neg,
                dir_only: prev_dir,
                names,
            }) = groups.last_mut()
            {
                if *prev_neg == negated && *prev_dir == dir_only {
                    names.insert(pat.to_owned());
                    return;
                }
            }
            let mut names = HashSet::new();
            names.insert(pat.to_owned());
            groups.push(CompiledRuleGroup::BasenameExactSet {
                negated,
                dir_only,
                names,
            });
        } else if let Some(prefix) = pat.strip_suffix('*') {
            if !has_glob_meta(prefix) {
                groups.push(CompiledRuleGroup::BasenamePrefix {
                    negated,
                    dir_only,
                    prefix: prefix.to_owned(),
                });
                return;
            }
            groups.push(CompiledRuleGroup::BasenameGlob {
                negated,
                dir_only,
                pat: pat.to_owned(),
            });
        } else if let Some(suffix) = pat.strip_prefix('*') {
            if !has_glob_meta(suffix) {
                groups.push(CompiledRuleGroup::BasenameSuffix {
                    negated,
                    dir_only,
                    suffix: suffix.to_owned(),
                });
                return;
            }
            groups.push(CompiledRuleGroup::BasenameGlob {
                negated,
                dir_only,
                pat: pat.to_owned(),
            });
        } else {
            groups.push(CompiledRuleGroup::BasenameGlob {
                negated,
                dir_only,
                pat: pat.to_owned(),
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.groups.is_empty() {
            return false;
        }
        let rel = rel_path.trim_start_matches("./").trim_start_matches('/');
        if rel.is_empty() {
            return false;
        }
        let basename = shlex_compat::posix_basename(rel);
        for group in self.groups.iter().rev() {
            if group.matches(rel, basename, is_dir) {
                return !group.negated();
            }
        }
        false
    }
}

pub fn gitignore_match(rel_path: &str, is_dir: bool, patterns: &[(String, bool)]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let rel = rel_path.trim_start_matches("./").trim_start_matches('/');
    if rel.is_empty() {
        return false;
    }
    let basename = shlex_compat::posix_basename(rel);
    for (raw_pat, negated) in patterns.iter().rev() {
        if single_gitignore_rule_matches(rel, basename, is_dir, raw_pat) {
            return !*negated;
        }
    }
    false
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
    #[cfg(unix)]
    let dir_fd = open(
        target,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok();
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
        let raw_name = entry.file_name();
        let name = raw_name.to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // Use `d_type` via `entry.file_type()` first (0 extra stat syscalls on
        // Linux/FUSE) so ignored directories, filtered non-regular entries, and
        // directories when `!include_dir_stat` never trigger `lstat`.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_symlink = ft.is_symlink();
        let is_dir = ft.is_dir();
        let is_file = ft.is_file();
        if respect_project_ignores && is_dir && ignore_set.contains(name.as_str()) {
            continue;
        }
        if !is_dir && !is_file && !include_non_regular {
            continue;
        }
        let path = entry.path();
        let (size, modified) = if is_file || include_dir_stat || include_non_regular {
            #[cfg(unix)]
            let fast = if let Some(ref dfd) = dir_fd {
                let Ok(st) = statat(dfd, &raw_name, AtFlags::SYMLINK_NOFOLLOW) else {
                    continue;
                };
                let sz = if is_dir {
                    Value::Null
                } else {
                    json!(u64::try_from(st.st_size).unwrap_or(0))
                };
                let mtime = if st.st_mtime >= 0 {
                    json!(st.st_mtime as f64 + (st.st_mtime_nsec as f64 / 1_000_000_000.0))
                } else {
                    Value::Null
                };
                Some((sz, mtime))
            } else {
                None
            };
            #[cfg(not(unix))]
            let fast: Option<(Value, Value)> = None;

            if let Some(pair) = fast {
                pair
            } else {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let sz = if is_dir {
                    Value::Null
                } else {
                    json!(meta.len())
                };
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| json!(d.as_secs_f64()))
                    .unwrap_or(Value::Null);
                (sz, mtime)
            }
        } else {
            (Value::Null, Value::Null)
        };
        let lower = name.to_lowercase();
        let path_str = path.to_string_lossy().into_owned();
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
    let capability_note = "[limited built-in fallback: rg is unavailable and GNU grep is missing or cannot apply this include glob; supports case-insensitive regex, one include glob, and text files only]\n";
    let regex = match RegexBuilder::new(pattern).case_insensitive(true).build() {
        Ok(r) => r,
        Err(e) => return Ok(format!("{capability_note}Invalid pattern: {e}")),
    };
    let include_glob = match include.filter(|s| !s.is_empty()) {
        Some(inc) => Some(ProjectGlob::compile(inc, false)?),
        None => None,
    };
    let gi = CompiledGitignore::from_dir(base, ignore_rule_files);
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
                if !gi.is_empty() && gi.is_ignored(&d_rel, true) {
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
            if !gi.is_empty() && gi.is_ignored(&f_rel, false) {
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
    let gi = if respect_project_ignores {
        CompiledGitignore::from_dir(base, ignore_rule_files)
    } else {
        CompiledGitignore::default()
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
    let target_path = Path::new(target).to_path_buf();
    let initial_rel: Option<String> = target_path
        .strip_prefix(base_path)
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    let mut matches: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    let mut error_notices = 0usize;
    let mut stack = vec![(target_path, initial_rel)];

    while let Some((root, rel_prefix)) = stack.pop() {
        let mut child_dirs = Vec::new();
        match fs::read_dir(&root) {
            Ok(rd) => {
                #[cfg(unix)]
                let dir_fd = open(
                    &root,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .ok();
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
                    // Inspect `d_type` via `entry_res.file_type()` (0 extra syscalls)
                    // and filter ignored directories and non-matching globs BEFORE
                    // calling `fstatat(dir_fd, name, AT_SYMLINK_NOFOLLOW)` for file size.
                    let Ok(ft) = entry_res.file_type() else {
                        continue;
                    };
                    let raw_name = entry_res.file_name();
                    let name = raw_name.to_string_lossy();
                    let build_rel = |prefix: &Option<String>, leaf: &str| -> String {
                        match prefix {
                            Some(p) if p.is_empty() => leaf.to_owned(),
                            Some(p) => {
                                let mut s = String::with_capacity(p.len() + 1 + leaf.len());
                                s.push_str(p);
                                s.push('/');
                                s.push_str(leaf);
                                s
                            }
                            None => rel_to_base(&root.join(leaf), base_path),
                        }
                    };
                    if ft.is_dir() {
                        if respect_project_ignores && ignore_dir_set.contains(name.as_ref()) {
                            continue;
                        }
                        let child_rel = rel_prefix.as_ref().map(|p| {
                            if p.is_empty() {
                                name.as_ref().to_owned()
                            } else {
                                let mut s = String::with_capacity(p.len() + 1 + name.len());
                                s.push_str(p);
                                s.push('/');
                                s.push_str(name.as_ref());
                                s
                            }
                        });
                        if !gi.is_empty() {
                            let rel_for_gi = match &child_rel {
                                Some(s) => s.as_str(),
                                None => "",
                            };
                            let owned_gi;
                            let gi_target = if !rel_for_gi.is_empty() {
                                rel_for_gi
                            } else {
                                owned_gi = rel_to_base(&root.join(&raw_name), base_path);
                                owned_gi.as_str()
                            };
                            if gi.is_ignored(gi_target, true) {
                                continue;
                            }
                        }
                        child_dirs.push((root.join(&raw_name), child_rel));
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }
                    let mut cached_rel: Option<String> = None;
                    let selected = if let Some(ref g) = compiled_glob {
                        if g.name_only {
                            g.matches(name.as_ref())
                        } else {
                            let rel = build_rel(&rel_prefix, name.as_ref());
                            let hit = g.matches(&rel);
                            cached_rel = Some(rel);
                            hit
                        }
                    } else if case_sensitive {
                        shlex_compat::fnmatchcase(name.as_ref(), &cmp_pat)
                    } else {
                        let lowered = name.to_lowercase();
                        shlex_compat::fnmatchcase(&lowered, &cmp_pat)
                    };
                    if !selected {
                        continue;
                    }
                    let rel = cached_rel.unwrap_or_else(|| build_rel(&rel_prefix, name.as_ref()));
                    if !gi.is_empty() && gi.is_ignored(&rel, false) {
                        continue;
                    }
                    #[cfg(unix)]
                    let size_fast = if let Some(ref dfd) = dir_fd {
                        let Ok(st) = statat(dfd, &raw_name, AtFlags::SYMLINK_NOFOLLOW) else {
                            continue;
                        };
                        Some(u64::try_from(st.st_size).unwrap_or(0))
                    } else {
                        None
                    };
                    #[cfg(not(unix))]
                    let size_fast: Option<u64> = None;

                    let size = if let Some(sz) = size_fast {
                        sz
                    } else {
                        let Ok(meta) = fs::symlink_metadata(root.join(&raw_name)) else {
                            continue;
                        };
                        meta.len()
                    };
                    matches.push(json!([rel, size]));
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

    #[test]
    fn compiled_gitignore_respects_root_anchors_negations_and_double_star() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-compiled-gitignore-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".gitignore"),
            "\
/tools/
/data/
/scripts/*
!/scripts/smoke_server.sh
!/scripts/deploy_local.sh
/.agents/*
!/.agents/skills/
uploads/*
!uploads/images/
uploads/images/*
!uploads/images/.gitkeep
lib/.project_sessions/
**/.project_indexes/
target-*/
*.log
.tofu*
",
        )
        .unwrap();
        let base = dir.to_string_lossy().into_owned();
        let rule_files = vec![".gitignore".to_owned()];
        let patterns = load_gitignore_patterns(&base, &rule_files);
        let compiled = CompiledGitignore::from_patterns(&patterns);

        let cases = [
            // Root-anchored `/tools/` ignores root `tools/`, NEVER nested `packages/.../tools/`.
            ("tools", true, true),
            ("packages/tofu-core-rs/src/engine/tools", true, false),
            (
                "packages/tofu-core-rs/src/engine/tools/search.rs",
                false,
                false,
            ),
            // Root-anchored `/data/` ignores root `data/`, NEVER nested `lib/model_info/data/`.
            ("data", true, true),
            ("lib/model_info/data", true, false),
            ("lib/model_info/data/openai.json", false, false),
            // Root direct child glob + negations.
            ("scripts/scratch.sh", false, true),
            ("scripts/smoke_server.sh", false, false),
            ("scripts/deploy_local.sh", false, false),
            ("packages/foo/scripts/bar.sh", false, false),
            // Direct child `*` does not swallow files inside negated child dir.
            (".agents/cache", true, true),
            (".agents/skills", true, false),
            (".agents/skills/my-skill/SKILL.md", false, false),
            // Multi-level negation chain.
            ("uploads/stray.png", false, true),
            ("uploads/images", true, false),
            ("uploads/images/photo.png", false, true),
            ("uploads/images/.gitkeep", false, false),
            // Internal slash is root-anchored; `**/` matches any depth including root.
            ("lib/.project_sessions", true, true),
            ("nested/lib/.project_sessions", true, false),
            (".project_indexes", true, true),
            ("a/b/.project_indexes", true, true),
            // Unanchored dir prefix / suffix / basename patterns.
            ("packages/tofu-db/target-bench", true, true),
            ("packages/tofu-db/target-bench", false, false),
            ("logs/server.log", false, true),
            (".tofu", true, true),
            (".tofu/worktrees/x", true, false),
            ("a/.tofu_trash", true, true),
        ];

        for (rel, is_dir, expected) in cases {
            assert_eq!(
                compiled.is_ignored(rel, is_dir),
                expected,
                "CompiledGitignore mismatch for rel={rel:?} is_dir={is_dir}"
            );
            assert_eq!(
                gitignore_match(rel, is_dir, &patterns),
                expected,
                "gitignore_match mismatch for rel={rel:?} is_dir={is_dir}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
