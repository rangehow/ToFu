use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::ignore_globs::*;
use super::roots::*;
use super::semantics::*;

// `read_tools.tool_grep` / `_format_grep_output` presentation bounds.
pub(super) const GREP_DEFAULT_RESULTS: i64 = 50;
pub(super) const GREP_MAX_RESULTS: i64 = 500;
pub(super) const GREP_MAX_CONTEXT: i64 = 10;
pub(super) const GREP_MAX_LINE_CHARS: usize = 300;
pub(super) const GREP_MAX_CHARS: usize = 12_000;
pub(super) const GREP_MAX_CHARS_WITH_CONTEXT: usize = 20_000;
pub(super) const WITHHELD_LIST_MAX: usize = 8;
// `read_tools.tool_find_files` / `_python_find` bounds.
pub(super) const FIND_DEFAULT_RESULTS: i64 = 100;
pub(super) const FIND_MAX_RESULTS: i64 = 500;
pub(super) const FIND_ERROR_NOTICES: usize = 8;

pub fn grep_search(params: &Value) -> Value {
    guarded((|| {
        let pattern = params
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty());
        let Some(pattern) = pattern else {
            return Err("pattern must be a non-empty string".into());
        };
        let (_, target) = resolve(params, params.get("path"))?;
        let include = params
            .get("include")
            .and_then(Value::as_str)
            .filter(|i| !i.is_empty());
        let context = match params.get("context_lines").filter(|v| truthy(Some(v))) {
            Some(v) => py_int(v)?.clamp(0, GREP_MAX_CONTEXT) as usize,
            None => 0,
        };
        let cap = match params.get("max_results").filter(|v| truthy(Some(v))) {
            Some(v) => py_int(v)?.clamp(1, GREP_MAX_RESULTS) as usize,
            None => GREP_DEFAULT_RESULTS as usize,
        };
        Ok(json!({"matches": tool_grep(&target, pattern, include, context, cap)}))
    })())
}

pub fn find_files(params: &Value) -> Value {
    guarded((|| {
        let (root, target) = resolve(params, params.get("path"))?;
        let shell_output = truthy(params.get("shell_output"));
        if shell_output && !target.is_dir() {
            return Err(format!(
                "not a directory: {}",
                py_repr_value(params.get("path"))
            ));
        }
        let pattern = params
            .get("pattern")
            .filter(|p| truthy(Some(p)))
            .map(py_str)
            .unwrap_or_else(|| "*".into());
        let cap = match params.get("max_results").filter(|v| truthy(Some(v))) {
            Some(v) => py_int(v)?.clamp(1, FIND_MAX_RESULTS) as usize,
            None => FIND_DEFAULT_RESULTS as usize,
        };
        let respect = params
            .get("respect_project_ignores")
            .map(|v| truthy(Some(v)))
            .unwrap_or(true);
        let case_sensitive = truthy(params.get("case_sensitive"));
        let files = if shell_output {
            let rel = params
                .get("path")
                .filter(|p| truthy(Some(p)))
                .map(py_str)
                .unwrap_or_else(|| ".".into());
            tool_find_files(
                &root,
                &target,
                &pattern,
                Some(&rel),
                cap,
                case_sensitive,
                true,
                respect,
            )
        } else {
            tool_find_files(
                &target,
                &target,
                &pattern,
                None,
                cap,
                case_sensitive,
                false,
                respect,
            )
        };
        Ok(json!({"files": files}))
    })())
}

/// `scanner._fmt_size`.
pub(super) fn fmt_size(n: u64) -> String {
    if n < 1024 {
        format!("{n}B")
    } else if n < 1024 * 1024 {
        format!("{:.1}KB", n as f64 / 1024.0)
    } else {
        format!("{:.1}MB", n as f64 / 1024.0 / 1024.0)
    }
}

/// One `(match count, lowest line, highest line)` per file.
pub(super) type FileStats = BTreeMap<String, (usize, usize, usize)>;

pub(super) fn merge_stats(stats: &mut FileStats, path: &str, count: usize, lo: usize, hi: usize) {
    let entry = stats.entry(path.to_string()).or_insert((0, 0, 0));
    entry.0 += count;
    if lo > 0 {
        entry.1 = if entry.1 > 0 { entry.1.min(lo) } else { lo };
    }
    if hi > 0 {
        entry.2 = entry.2.max(hi);
    }
}

/// Recursive regex search with the result text of `read_tools.tool_grep`
/// (ripgrep backend: case-insensitive, hidden files searched, `IGNORE_DIRS`
/// and root ignore rules pruned, binary files skipped, symlinks not followed).
pub(super) fn tool_grep(
    target: &Path,
    pattern: &str,
    include: Option<&str>,
    context: usize,
    cap: usize,
) -> String {
    if !target.exists() {
        return "Path not found: .. Nothing was searched.".into();
    }
    let include_glob = match include.map(|i| compile_glob(i, false)) {
        Some(Err(error)) => return glob_rejection("include", include.unwrap_or(""), &error),
        Some(Ok(glob)) => Some(glob),
        None => None,
    };
    let regex = match regex::RegexBuilder::new(pattern).case_insensitive(true).build() {
        Ok(regex) => regex,
        Err(error) => {
            return format!(
                "Invalid pattern: {error}\nNothing was searched. `pattern` is a Rust regex: escape ( ) [ ] {{ }} . * + ? | ^ $ \\ with a backslash to match them literally; `include` is a glob such as `*.py`."
            )
        }
    };
    let single = target.is_file();
    let mut files: Vec<(PathBuf, Option<String>)> = Vec::new();
    if single {
        files.push((target.to_path_buf(), None));
    } else {
        let rules = load_ignore_rules(target);
        let mut stack = vec![target.to_path_buf()];
        // Depth-first in name order: a directory's entries before the next sibling.
        let mut ordered: Vec<(PathBuf, Option<String>)> = Vec::new();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = sorted_entries(&dir) else {
                continue;
            };
            let mut children = Vec::new();
            for entry in entries {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = relative_slash(&path, target);
                if kind.is_dir() {
                    if IGNORE_DIRS.contains(&name.as_str()) || ignore_match(&rel, true, &rules) {
                        continue;
                    }
                    children.push(path);
                } else if kind.is_file() {
                    if ignore_match(&rel, false, &rules) {
                        continue;
                    }
                    if include_glob.as_ref().is_some_and(|g| !g.is_match(&rel)) {
                        continue;
                    }
                    ordered.push((path, Some(rel)));
                }
            }
            stack.extend(children.into_iter().rev());
        }
        files = ordered;
    }

    let mut records: Vec<String> = Vec::new();
    let mut shown = 0usize;
    let mut last_lineno = 0usize;
    let mut remainder = FileStats::new();
    let mut remainder_total = 0usize;
    for (path, rel) in &files {
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text
            .split_terminator('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let hits: Vec<usize> = (0..lines.len())
            .filter(|&i| regex.is_match(lines[i]))
            .collect();
        let mut emitted_until: Option<usize> = None; // last emitted line index of this file
        for &hit in &hits {
            if shown >= cap {
                remainder_total += 1;
                merge_stats(
                    &mut remainder,
                    rel.as_deref().unwrap_or(""),
                    1,
                    hit + 1,
                    hit + 1,
                );
                continue;
            }
            let start = hit.saturating_sub(context);
            let start = emitted_until.map_or(start, |e| start.max(e + 1));
            if context > 0 && !records.is_empty() && emitted_until.is_none_or(|e| start > e + 1) {
                records.push("--".into());
            }
            let render = |i: usize, sep: char| match rel {
                Some(rel) => format!("{rel}\0{}{sep}{}", i + 1, lines[i]),
                None => format!("{}{sep}{}", i + 1, lines[i]),
            };
            for i in start..hit {
                records.push(render(i, '-'));
            }
            records.push(render(hit, ':'));
            shown += 1;
            last_lineno = hit + 1;
            emitted_until = Some(hit);
            if shown < cap {
                let next_hit = hits.iter().find(|&&h| h > hit).copied();
                let end = (hit + context).min(lines.len().saturating_sub(1));
                let end = next_hit.map_or(end, |n| end.min(n.saturating_sub(1)));
                for i in hit + 1..=end.max(hit) {
                    if i > hit {
                        records.push(render(i, '-'));
                        emitted_until = Some(i);
                    }
                }
            }
        }
    }
    format_grep_output(
        records,
        pattern,
        include,
        context,
        shown,
        last_lineno,
        remainder,
        remainder_total,
    )
}

pub(super) fn is_match_record(line: &str) -> bool {
    let rest = line.split_once('\0').map_or(line, |(_, rest)| rest);
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && rest[digits..].starts_with(':')
}

pub(super) fn record_lineno(line: &str) -> usize {
    let rest = line.split_once('\0').map_or(line, |(_, rest)| rest);
    rest.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

/// `read_tools._format_grep_output` over the records the search produced.
#[allow(clippy::too_many_arguments)]
pub(super) fn format_grep_output(
    records: Vec<String>,
    pattern: &str,
    include: Option<&str>,
    context: usize,
    shown: usize,
    last_lineno: usize,
    remainder: FileStats,
    remainder_total: usize,
) -> String {
    if records.is_empty() {
        let mut hint = format!("No matches found for: {pattern}");
        if let Some(include) = include {
            hint.push_str(&format!(" in {include}"));
        }
        if pattern.contains('\\') || pattern.contains(".*") || pattern.contains('|') {
            hint.push_str("\nHint: pattern looks like complex regex. Try a simpler literal substring instead.");
        } else {
            hint.push_str("\nHint: try a shorter/broader substring, or check spelling. Search is case-insensitive.");
        }
        return hint;
    }
    let max_total_chars = if context > 0 {
        GREP_MAX_CHARS_WITH_CONTEXT
    } else {
        GREP_MAX_CHARS
    };
    let mut rel_lines: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut match_count = 0usize;
    let mut displayed_last = 0usize;
    let mut cut: Option<usize> = None;
    for (idx, line) in records.iter().enumerate() {
        let is_match = is_match_record(line);
        let mut rendered = line.clone();
        if rendered.chars().count() > GREP_MAX_LINE_CHARS {
            rendered = format!(
                "{}  \u{2026}(truncated)",
                crate::util::truncate_chars(&rendered, GREP_MAX_LINE_CHARS)
            );
        }
        total_chars += rendered.chars().count() + 1;
        if total_chars > max_total_chars {
            cut = Some(idx);
            break;
        }
        if is_match {
            match_count += 1;
            displayed_last = record_lineno(line);
        }
        rel_lines.push(rendered);
    }
    let _ = shown;
    let mut grouped = group_grep_lines(rel_lines);
    if let Some(cut) = cut {
        let mut unshown = FileStats::new();
        let mut unshown_total = 0;
        for line in &records[cut..] {
            if !is_match_record(line) {
                continue;
            }
            let path = line.split_once('\0').map_or("", |(p, _)| p);
            let lineno = record_lineno(line);
            unshown_total += 1;
            merge_stats(&mut unshown, path, 1, lineno, lineno);
        }
        for (path, (count, lo, hi)) in &remainder {
            merge_stats(&mut unshown, path, *count, *lo, *hi);
        }
        grouped.extend(render_withheld(
            match_count,
            "chars",
            max_total_chars,
            displayed_last,
            &unshown,
            unshown_total + remainder_total,
        ));
    } else if remainder_total > 0 {
        grouped.extend(render_withheld(
            match_count,
            "cap",
            max_total_chars,
            last_lineno,
            &remainder,
            remainder_total,
        ));
    }
    let mut header = format!("grep \"{pattern}\"");
    if let Some(include) = include {
        header.push_str(&format!(" ({include})"));
    }
    header.push_str(&format!(" \u{2014} {match_count} matches:\n\n"));
    header + &grouped.join("\n")
}

/// `read_tools._group_grep_lines`: one header per run of one file's records.
pub(super) fn group_grep_lines(lines: Vec<String>) -> Vec<String> {
    let mut grouped = Vec::new();
    let mut current: Option<String> = None;
    for line in lines {
        match line.split_once('\0') {
            None => {
                if line == "--" {
                    current = None;
                }
                grouped.push(line);
            }
            Some((path, rest)) => {
                if current.as_deref() != Some(path) {
                    grouped.push(path.to_string());
                    current = Some(path.to_string());
                }
                grouped.push(rest.to_string());
            }
        }
    }
    grouped
}

/// `read_tools._render_withheld`: one summary line plus one recovery hint.
pub(super) fn render_withheld(
    shown: usize,
    fired: &str,
    max_total_chars: usize,
    last_lineno: usize,
    files: &FileStats,
    total_more: usize,
) -> Vec<String> {
    let mut ranked: Vec<(&String, &(usize, usize, usize))> = files.iter().collect();
    ranked.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(b.0)));
    let mut parts: Vec<String> = ranked
        .iter()
        .take(WITHHELD_LIST_MAX)
        .map(|(path, (count, lo, hi))| {
            let mut entry = if path.is_empty() {
                format!("this file ({count}")
            } else {
                format!("{path} ({count}")
            };
            if *hi > 0 {
                if lo == hi {
                    entry.push_str(&format!(", line {lo}"));
                } else {
                    entry.push_str(&format!(", lines {lo}\u{2013}{hi}"));
                }
            }
            entry + ")"
        })
        .collect();
    if ranked.len() > WITHHELD_LIST_MAX {
        parts.push(format!("+{} more files", ranked.len() - WITHHELD_LIST_MAX));
    }
    let lead = if fired == "chars" {
        format!("\u{2026} ({shown} shown at {max_total_chars}-char limit")
    } else {
        format!("\u{2026} ({shown} shown")
    };
    let line1 = format!(
        "{lead} \u{2014} {total_more} more matches: {})",
        parts.join("; ")
    );
    let line2 = if ranked.len() == 1 && last_lineno > 0 {
        format!("[page with from_line={}]", last_lineno + 1)
    } else {
        "[narrow with path= or include=; page within one file with from_line=N]".into()
    };
    vec![line1, line2]
}

/// `read_tools.tool_find_files` (Python walk backend).
#[allow(clippy::too_many_arguments)]
pub(super) fn tool_find_files(
    base: &Path,
    target: &Path,
    pattern: &str,
    rel_path: Option<&str>,
    cap: usize,
    case_sensitive: bool,
    shell_output: bool,
    respect_project_ignores: bool,
) -> String {
    if !target.is_dir() {
        let shown = rel_path.unwrap_or(".");
        return if shell_output {
            format!("find: '{shown}': No such directory")
        } else {
            format!("Not a directory: {shown}")
        };
    }
    type Selector = Box<dyn Fn(&str, &str) -> bool>;
    let selector: Selector = if shell_output {
        let comparable = if case_sensitive {
            pattern.to_string()
        } else {
            pattern.to_lowercase()
        };
        Box::new(move |name: &str, _rel: &str| {
            if case_sensitive {
                fnmatch(name, &comparable)
            } else {
                fnmatch(&name.to_lowercase(), &comparable)
            }
        })
    } else {
        let mut stripped = pattern;
        while let Some(rest) = stripped.strip_prefix("**/") {
            stripped = rest;
        }
        let match_pattern = if stripped.contains('/') {
            pattern
        } else {
            stripped
        };
        match compile_glob(match_pattern, case_sensitive) {
            Ok(glob) => Box::new(move |_name: &str, rel: &str| glob.is_match(rel)),
            Err(error) => return glob_rejection("pattern", pattern, &error),
        }
    };
    let rules = if respect_project_ignores {
        load_ignore_rules(base)
    } else {
        Vec::new()
    };
    let query_cap = cap + 1;
    let mut matches: Vec<(String, u64)> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let mut stack = vec![target.to_path_buf()];
    'walk: while let Some(dir) = stack.pop() {
        let entries = match sorted_entries(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                if notices.len() < FIND_ERROR_NOTICES {
                    notices.push(format!(
                        "[unable to scan {}: {error}]",
                        relative_slash(&dir, base)
                    ));
                }
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = relative_slash(&path, base);
            if kind.is_dir() {
                if respect_project_ignores && IGNORE_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if ignore_match(&rel, true, &rules) {
                    continue;
                }
                children.push(path);
                continue;
            }
            if !kind.is_file() || !selector(&name, &rel) || ignore_match(&rel, false, &rules) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            matches.push((rel, meta.len()));
            if matches.len() >= query_cap {
                break 'walk;
            }
        }
        stack.extend(children.into_iter().rev());
    }
    if matches.is_empty() && notices.is_empty() {
        return if shell_output {
            String::new()
        } else {
            format!("No files matching: {pattern}")
        };
    }
    let capped = matches.len() > cap;
    matches.truncate(cap);
    let capped_notice = format!("[results capped at {cap}; narrow the pattern or path]");
    if shell_output {
        let requested = rel_path.unwrap_or(".");
        let dot_prefixed = requested == "." || requested.starts_with("./");
        let mut lines: Vec<String> = matches
            .iter()
            .map(|(rel, _)| {
                if dot_prefixed && !rel.starts_with("./") {
                    format!("./{rel}")
                } else {
                    rel.clone()
                }
            })
            .collect();
        lines.extend(notices.iter().map(|n| format!("find: {n}")));
        if capped {
            lines.push(format!("find: {capped_notice}"));
        }
        return lines.join("\n");
    }
    let mut header = format!("Files matching \"{pattern}\"");
    if let Some(rel) = rel_path {
        header.push_str(&format!(" in {rel}"));
    }
    let mut rendered: Vec<String> = matches
        .iter()
        .map(|(rel, size)| format!("  {rel} ({})", fmt_size(*size)))
        .collect();
    rendered.extend(notices.iter().map(|n| format!("  {n}")));
    if capped {
        rendered.push(format!("  {capped_notice}"));
    }
    format!(
        "{header} ({} found):\n\n{}",
        matches.len(),
        rendered.join("\n")
    )
}
