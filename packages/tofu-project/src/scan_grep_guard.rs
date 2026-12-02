//! Unbounded recursive-scan guard and filesystem-grep redirect guard.
//!
//! Pure-Rust port of `lib/project_mod/command_analysis.py` L7420–7790.

use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::command_heredoc::command_rewrite_text;
use crate::shell_lex::{
    env_assignment_guard_re, shell_words, split_pipeline, split_pipeline_spans,
    unwrap_command_parts, ShellWord,
};
use crate::shlex_compat::{
    char_to_byte_offset, expanduser_env, posix_basename, posix_join, posix_realpath, shlex_quote,
};

const GREP_ARG_FLAGS: &[&str] = &[
    "-e",
    "-f",
    "-m",
    "-A",
    "-B",
    "-C",
    "--max-count",
    "--after-context",
    "--before-context",
    "--context",
    "--include",
    "--exclude",
    "--exclude-dir",
    "--binary-files",
    "--directories",
    "--label",
    "--threads",
    "--regexp",
    "--file",
];

const FLAGGED_RECURSIVE: &[&str] = &["grep", "egrep", "fgrep"];
const INHERENT_RECURSIVE: &[&str] = &[
    "find", "rg", "ag", "ack", "fd", "fdfind", "tree", "du", "ncdu", "cloc",
];
const BOUNDED_SCAN_BINARIES: &[&str] = &["find"];
const SCAN_PREFIX_KEYWORDS: &[&str] = &["if", "while", "until", "!", "time"];
const SCAN_WRAPPERS: &[&str] = &["command", "builtin", "exec"];
const GREP_REDIRECT_BINARIES: &[&str] = &["grep", "egrep", "fgrep"];
const GREP_SHORT_ARG_CHARS: &str = "efmABCdD";

pub fn redir_fused_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d*(?:>>?|<|&>|>&)\S").expect("redir_fused_re"))
}

pub fn redir_bare_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d*(?:>>?|<|&>|>&)$").expect("redir_bare_re"))
}

fn timeout_wrapper_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^timeout\b").expect("timeout_wrapper_re"))
}

fn leading_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\w+=\S*\s+").expect("leading_env_re"))
}

fn expandvars_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$(\w+|\{[^}]*\})").expect("expandvars_re"))
}

fn expandvars_env(path: &str, env: &HashMap<String, String>) -> String {
    if !path.contains('$') {
        return path.to_owned();
    }
    expandvars_re()
        .replace_all(path, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).expect("full").as_str();
            let raw = caps.get(1).expect("name").as_str();
            let name = raw
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or(raw);
            env.get(name).cloned().unwrap_or_else(|| full.to_owned())
        })
        .into_owned()
}

fn strip_quotes(tok: &str) -> &str {
    let bytes = tok.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'"' | b'\'') && bytes[bytes.len() - 1] == bytes[0] {
        &tok[1..tok.len() - 1]
    } else {
        tok
    }
}

fn scan_targets_for_segment(parts: &[String], recursive_flagged: bool) -> Vec<String> {
    let mut positionals = Vec::new();
    let mut saw_pattern_flag = false;
    let mut i = 1usize;
    while i < parts.len() {
        let tok = parts[i].as_str();
        if tok.starts_with("--") {
            let name = tok.split('=').next().unwrap_or(tok);
            if GREP_ARG_FLAGS.contains(&name) && !tok.contains('=') {
                if matches!(name, "--regexp" | "--file") {
                    saw_pattern_flag = true;
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if tok.starts_with('-') && tok != "-" {
            if GREP_ARG_FLAGS.contains(&tok) {
                if matches!(tok, "-e" | "-f") {
                    saw_pattern_flag = true;
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        positionals.push(tok.to_owned());
        i += 1;
    }
    if recursive_flagged && !saw_pattern_flag && !positionals.is_empty() {
        positionals.remove(0);
    }
    positionals
}

fn scan_binary_word_index(words: &[ShellWord]) -> usize {
    let mut i = 0usize;
    while i < words.len() {
        let word = &words[i];
        if !word.squote
            && !word.dquote
            && (env_assignment_guard_re().is_match(&word.text)
                || SCAN_PREFIX_KEYWORDS.contains(&word.text.as_str()))
        {
            i += 1;
            continue;
        }
        break;
    }
    if i < words.len() && SCAN_WRAPPERS.contains(&posix_basename(&words[i].text)) {
        i += 1;
        while i < words.len() && words[i].text.starts_with('-') {
            i += 1;
        }
    }
    i
}

pub fn bound_scan_segments(
    command: &str,
    timeout_binary: &str,
    seconds: i64,
    timeout_args: Option<&[String]>,
) -> (String, usize) {
    let secs = seconds.max(1);
    if command.is_empty() || timeout_binary.is_empty() {
        return (command.to_owned(), 0);
    }
    let default_args = ["--signal=TERM".to_owned(), "--kill-after=2s".to_owned()];
    let targs = timeout_args.unwrap_or(&default_args);
    let mut prefix_parts = vec![shlex_quote(timeout_binary)];
    prefix_parts.extend(targs.iter().map(|a| shlex_quote(a)));
    prefix_parts.push(shlex_quote(&format!("{secs}s")));
    let quoted_prefix = prefix_parts.join(" ");

    let Some(text) = command_rewrite_text(command) else {
        return (command.to_owned(), 0);
    };
    let view = &text.view;
    let mut insertions: Vec<(usize, String)> = Vec::new();
    for (start, end) in split_pipeline_spans(view, false) {
        let words = shell_words(&view[start..end], false, false).unwrap_or_default();
        let index = scan_binary_word_index(&words);
        if index >= words.len() {
            continue;
        }
        let base = posix_basename(&words[index].text);
        if !BOUNDED_SCAN_BINARIES.contains(&base) {
            continue;
        }
        let char_at = view[..start + words[index].start].chars().count();
        insertions.push((char_at, format!("{quoted_prefix} ")));
    }
    let count = insertions.len();
    insertions.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut rewritten = command.to_owned();
    for (char_at, ins) in insertions {
        let byte_at = char_to_byte_offset(&rewritten, char_at);
        rewritten.insert_str(byte_at, &ins);
    }
    (rewritten, count)
}

pub fn unbounded_recursive_scan_target(
    command: &str,
    cwd: Option<&str>,
    env: &HashMap<String, String>,
) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    let cwd_real = cwd.filter(|c| !c.is_empty()).map(posix_realpath);
    let view_owned;
    let scan_src = match command_rewrite_text(command) {
        Some(rt) => {
            view_owned = rt.view;
            view_owned.as_str()
        }
        None => command,
    };
    let home = env.get("HOME").map(String::as_str);

    for raw_seg in split_pipeline(scan_src) {
        let mut seg = raw_seg.trim().to_owned();
        if seg.is_empty() {
            continue;
        }
        while let Some(m) = leading_env_re().find(&seg) {
            seg = seg[m.end()..].to_owned();
        }
        let raw_words: Vec<String> = shell_words(&seg, false, false)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.text)
            .collect();
        let parts = unwrap_command_parts(&raw_words);
        if parts.is_empty() {
            continue;
        }
        let base_cmd = posix_basename(&parts[0]);
        if timeout_wrapper_re().is_match(base_cmd) {
            continue;
        }
        let targets = if FLAGGED_RECURSIVE.contains(&base_cmd) {
            let recursive = parts[1..].iter().any(|f| {
                f.starts_with('-')
                    && f != "-"
                    && (f == "--recursive"
                        || (!f.starts_with("--") && (f[1..].contains('r') || f[1..].contains('R'))))
            });
            if !recursive {
                continue;
            }
            scan_targets_for_segment(&parts, true)
        } else if INHERENT_RECURSIVE.contains(&base_cmd) {
            scan_targets_for_segment(&parts, false)
        } else {
            continue;
        };
        if targets.is_empty() {
            continue;
        }
        for raw in targets {
            let tok = strip_quotes(&raw);
            if tok.is_empty() || tok == "-" {
                continue;
            }
            if !(tok.starts_with('/')
                || tok.starts_with("..")
                || tok.starts_with('~')
                || tok.starts_with('.')
                || tok.contains('/'))
            {
                continue;
            }
            let expanded = expanduser_env(&expandvars_env(tok, env), home);
            if expanded.is_empty() {
                continue;
            }
            let resolved = if expanded.starts_with('/') {
                posix_realpath(&expanded)
            } else {
                let Some(ref cwdr) = cwd_real else {
                    continue;
                };
                posix_realpath(&posix_join(cwdr, &expanded))
            };
            if let Some(ref cwdr) = cwd_real {
                let cwdr_slash = format!("{cwdr}/");
                if resolved == *cwdr || resolved.starts_with(&cwdr_slash) {
                    continue;
                }
                let res_slash = format!("{resolved}/");
                if cwdr_slash.starts_with(&res_slash) || *cwdr == resolved {
                    return Some(raw);
                }
            }
            let depth = resolved.split('/').filter(|c| !c.is_empty()).count();
            if (resolved == "/mnt" || resolved.starts_with("/mnt/")) && depth <= 3 {
                return Some(raw);
            }
        }
    }
    None
}

pub fn strip_redirection_tokens(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if redir_bare_re().is_match(tok) {
            i += 2;
            continue;
        }
        if redir_fused_re().is_match(tok) {
            i += 1;
            continue;
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

pub fn grep_segment_reads_filesystem(parts: &[String]) -> bool {
    let mut positionals: Vec<&str> = Vec::new();
    let mut saw_pattern_flag = false;
    let mut recursive = false;
    let mut i = 1usize;
    while i < parts.len() {
        let tok = parts[i].as_str();
        if tok == "--" {
            positionals.extend(parts[i + 1..].iter().map(String::as_str));
            break;
        }
        if tok.starts_with("--") {
            let name = tok.split('=').next().unwrap_or(tok);
            if matches!(name, "--recursive" | "--dereference-recursive") {
                recursive = true;
            } else if matches!(name, "--regexp" | "--file") {
                saw_pattern_flag = true;
            }
            if GREP_ARG_FLAGS.contains(&name) && !tok.contains('=') {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if tok.starts_with('-') && tok != "-" {
            let chars: Vec<char> = tok[1..].chars().collect();
            let mut takes_next = false;
            for (j, &ch) in chars.iter().enumerate() {
                if matches!(ch, 'r' | 'R') {
                    recursive = true;
                } else if GREP_SHORT_ARG_CHARS.contains(ch) {
                    if matches!(ch, 'e' | 'f') {
                        saw_pattern_flag = true;
                    }
                    takes_next = j == chars.len() - 1;
                    break;
                }
            }
            i += if takes_next { 2 } else { 1 };
            continue;
        }
        positionals.push(tok);
        i += 1;
    }
    if recursive {
        return true;
    }
    if !saw_pattern_flag && !positionals.is_empty() {
        positionals.remove(0);
    }
    positionals.iter().any(|&t| t != "-")
}

pub fn grep_filesystem_segment(command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    let view_owned;
    let scan_src = match command_rewrite_text(command) {
        Some(rt) => {
            view_owned = rt.view;
            view_owned.as_str()
        }
        None => command,
    };
    for raw_seg in split_pipeline(scan_src) {
        let mut seg = raw_seg.trim().to_owned();
        if seg.is_empty() {
            continue;
        }
        while let Some(m) = leading_env_re().find(&seg) {
            seg = seg[m.end()..].to_owned();
        }
        let raw_words: Vec<String> = shell_words(&seg, false, false)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.text)
            .collect();
        let parts = unwrap_command_parts(&raw_words);
        if parts.is_empty() {
            continue;
        }
        if parts.iter().any(|t| t.starts_with("<<")) {
            continue;
        }
        if !GREP_REDIRECT_BINARIES.contains(&posix_basename(&parts[0])) {
            continue;
        }
        let mut stripped = vec![parts[0].clone()];
        stripped.extend(strip_redirection_tokens(&parts[1..]));
        if grep_segment_reads_filesystem(&stripped) {
            return Some(seg);
        }
    }
    None
}
