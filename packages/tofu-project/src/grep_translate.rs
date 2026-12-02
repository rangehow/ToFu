//! Translate a GNU grep argv to an equivalent ripgrep argv.
//!
//! Pure-Rust port of `lib/project_mod/grep_rg_translate.py`.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const RG_SAFE_ALPHA_ESCAPES: &str = "bBwWsS";
const GNU_LETTER_ESCAPES: &str = "ntrfv";
const ASCII_PUNCT: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~ ";

const GREP_SHORT_OPTS: &str = "EFGivwnxHhclLoqrsRIayUue:f:m:A:B:C:d:D:TPzbZ";
const GREP_LONG_OPTS: &[&str] = &[
    "extended-regexp",
    "basic-regexp",
    "fixed-strings",
    "ignore-case",
    "invert-match",
    "word-regexp",
    "line-regexp",
    "line-number",
    "with-filename",
    "no-filename",
    "count",
    "files-with-matches",
    "files-without-match",
    "only-matching",
    "quiet",
    "silent",
    "recursive",
    "dereference-recursive",
    "no-messages",
    "text",
    "regexp=",
    "file=",
    "max-count=",
    "after-context=",
    "before-context=",
    "context=",
    "include=",
    "exclude=",
    "exclude-dir=",
    "directories=",
    "binary-files=",
    "color=",
    "colour=",
    "line-buffered",
    "unix-byte-offsets",
    "null",
    "null-data",
    "byte-offset",
    "initial-tab",
    "perl-regexp",
    "label=",
    "exclude-from=",
    "group-separator=",
    "no-group-separator",
    "devices=",
    "binary",
    "mmap",
    "no-mmap",
    "help",
    "version",
    "ignore-file=",
];

fn translate_bracket(chars: &[char], i: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = i + 1;
    if j < n && chars[j] == '^' {
        j += 1;
    }
    if j < n && chars[j] == ']' {
        j += 1;
    }
    while j < n && chars[j] != ']' {
        if chars[j] == '[' && j + 1 < n && matches!(chars[j + 1], '.' | '=') {
            return None;
        }
        j += 1;
    }
    if j >= n {
        return None;
    }
    Some(j + 1)
}

pub fn translate_bre_pattern(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    let mut group_open = true;
    while i < n {
        let c = chars[i];
        let mut nxt_open = false;
        if c == '[' {
            let end = translate_bracket(&chars, i)?;
            for &ch in &chars[i..end] {
                out.push(ch);
            }
            i = end;
            group_open = false;
            continue;
        }
        if c == '\\' {
            if i + 1 >= n {
                return None;
            }
            let d = chars[i + 1];
            if matches!(d, '1'..='9' | '<' | '>') {
                return None;
            }
            if d == '\'' {
                out.push_str("\\z");
            } else if d == '`' {
                out.push_str("\\A");
            } else if "(){}+?|".contains(d) {
                out.push(d);
                nxt_open = matches!(d, '(' | '|');
            } else if RG_SAFE_ALPHA_ESCAPES.contains(d) {
                out.push('\\');
                out.push(d);
            } else if GNU_LETTER_ESCAPES.contains(d) {
                return None;
            } else if ASCII_PUNCT.contains(d) {
                out.push('\\');
                out.push(d);
            } else {
                return None;
            }
            i += 2;
            group_open = nxt_open;
            continue;
        }
        if "+?|(){}".contains(c) {
            out.push('\\');
            out.push(c);
        } else if c == '^' {
            if group_open {
                out.push('^');
            } else {
                out.push_str("\\^");
            }
        } else if c == '$' {
            if i == n - 1
                || (chars.get(i + 1) == Some(&'\\')
                    && matches!(chars.get(i + 2), Some(')') | Some('|')))
            {
                out.push('$');
            } else {
                out.push_str("\\$");
            }
        } else if c == '*' {
            if group_open {
                out.push_str("\\*");
            } else {
                out.push('*');
            }
        } else {
            out.push(c);
        }
        i += 1;
        group_open = false;
    }
    Some(out)
}

pub fn translate_ere_pattern(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '[' {
            let end = translate_bracket(&chars, i)?;
            for &ch in &chars[i..end] {
                out.push(ch);
            }
            i = end;
            continue;
        }
        if c == '\\' {
            if i + 1 >= n {
                return None;
            }
            let d = chars[i + 1];
            if matches!(d, '1'..='9' | '<' | '>') {
                return None;
            }
            if d == '\'' {
                out.push_str("\\z");
            } else if d == '`' {
                out.push_str("\\A");
            } else if RG_SAFE_ALPHA_ESCAPES.contains(d) {
                out.push('\\');
                out.push(d);
            } else if GNU_LETTER_ESCAPES.contains(d) {
                return None;
            } else if ASCII_PUNCT.contains(d) {
                out.push('\\');
                out.push(d);
            } else {
                return None;
            }
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    Some(out)
}

fn short_opt_takes_arg(ch: char) -> Option<bool> {
    let bytes = GREP_SHORT_OPTS.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' {
            continue;
        }
        if b as char == ch {
            return Some(bytes.get(idx + 1) == Some(&b':'));
        }
    }
    None
}

fn match_long_opt(name: &str) -> Option<(&'static str, bool)> {
    let mut exact: Option<(&'static str, bool)> = None;
    let mut matches: Vec<(&'static str, bool)> = Vec::new();
    for &spec in GREP_LONG_OPTS {
        let (opt_name, has_arg) = match spec.strip_suffix('=') {
            Some(stripped) => (stripped, true),
            None => (spec, false),
        };
        if opt_name == name {
            exact = Some((opt_name, has_arg));
            break;
        }
        if opt_name.starts_with(name) {
            matches.push((opt_name, has_arg));
        }
    }
    if let Some(found) = exact {
        return Some(found);
    }
    if matches.len() == 1 {
        return Some(matches[0]);
    }
    None
}

/// Exact port of Python's `getopt.gnu_getopt(argv, _GREP_SHORT_OPTS, _GREP_LONG_OPTS)`.
#[allow(clippy::type_complexity)]
fn gnu_getopt(argv: &[String]) -> Option<(Vec<(String, String)>, Vec<String>)> {
    let mut opts: Vec<(String, String)> = Vec::new();
    let mut prog_args: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < argv.len() {
        let arg = &argv[idx];
        if arg == "--" {
            prog_args.extend_from_slice(&argv[idx + 1..]);
            break;
        }
        if let Some(long_part) = arg.strip_prefix("--") {
            let (opt_raw, inline_val) = match long_part.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (long_part, None),
            };
            let (matched_name, has_arg) = match_long_opt(opt_raw)?;
            let val = if has_arg {
                if let Some(v) = inline_val {
                    v.to_owned()
                } else {
                    idx += 1;
                    argv.get(idx)?.clone()
                }
            } else if inline_val.is_some() {
                return None;
            } else {
                String::new()
            };
            opts.push((format!("--{matched_name}"), val));
            idx += 1;
        } else if arg.starts_with('-') && arg.len() > 1 {
            for (offset, ch) in arg[1..].char_indices() {
                let takes_arg = short_opt_takes_arg(ch)?;
                if takes_arg {
                    let rest = &arg[1 + offset + ch.len_utf8()..];
                    let val = if !rest.is_empty() {
                        rest.to_owned()
                    } else {
                        idx += 1;
                        argv.get(idx)?.clone()
                    };
                    opts.push((format!("-{ch}"), val));
                    break;
                } else {
                    opts.push((format!("-{ch}"), String::new()));
                }
            }
            idx += 1;
        } else {
            prog_args.push(arg.clone());
            idx += 1;
        }
    }
    Some((opts, prog_args))
}

pub fn default_probe(path: &str) -> &'static str {
    let p = Path::new(path);
    if p.is_dir() {
        return "dir";
    }
    if !p.is_file() {
        return if p.symlink_metadata().is_err() {
            "missing"
        } else {
            "other"
        };
    }
    let Ok(mut file) = File::open(p) else {
        return "other";
    };
    let mut buf = [0u8; 4096];
    let Ok(n) = file.read(&mut buf) else {
        return "other";
    };
    if buf[..n].contains(&0) {
        "binary"
    } else {
        "text"
    }
}

fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn posix_join(cwd: &str, operand: &str) -> String {
    if Path::new(operand).is_absolute() || cwd.is_empty() {
        operand.to_owned()
    } else if cwd.ends_with('/') {
        format!("{cwd}{operand}")
    } else {
        format!("{cwd}/{operand}")
    }
}

#[derive(Debug, Clone)]
pub struct ParsedGrepCall {
    pub rg: String,
    pub mode: &'static str,
    pub recursive: bool,
    pub follow: bool,
    pub binary_text_mode: bool,
    pub rg_flags: Vec<String>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub exclude_dirs: Vec<String>,
    pub pattern_files: Vec<String>,
    pub translated_patterns: Vec<String>,
    pub operands: Vec<String>,
    pub resolved_operands: Vec<String>,
}

pub fn parse_grep_for_rg(
    rg: &str,
    program: &str,
    argv: &[String],
    cwd: &str,
    safe_excludes: &[String],
) -> Option<ParsedGrepCall> {
    let (options, positionals) = gnu_getopt(argv)?;
    let invoked = posix_basename(program);
    let mut mode: &'static str = if invoked == "fgrep" {
        "fixed"
    } else if invoked == "egrep" {
        "ere"
    } else {
        "bre"
    };
    let mut patterns: Vec<String> = Vec::new();
    let mut pattern_files: Vec<String> = Vec::new();
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut exclude_dirs: Vec<String> = safe_excludes.to_vec();
    let mut recursive = false;
    let mut follow = false;
    let mut rg_flags: Vec<String> = Vec::new();
    let mut binary_text_mode = false;

    for (opt, value) in options {
        match opt.as_str() {
            "-E" | "--extended-regexp" => mode = "ere",
            "-G" | "--basic-regexp" => mode = "bre",
            "-F" | "--fixed-strings" => mode = "fixed",
            "-e" | "--regexp" => patterns.push(value),
            "-f" | "--file" => pattern_files.push(value),
            "-c" | "--count" => return None,
            "-r" | "--recursive" => recursive = true,
            "-R" | "--dereference-recursive" => {
                recursive = true;
                follow = true;
            }
            "-i" | "-y" | "--ignore-case" => rg_flags.push("-i".into()),
            "-v" | "--invert-match" => rg_flags.push("-v".into()),
            "-w" | "--word-regexp" => rg_flags.push("-w".into()),
            "-x" | "--line-regexp" => rg_flags.push("-x".into()),
            "-n" | "--line-number" => rg_flags.push("-n".into()),
            "-H" | "--with-filename" => rg_flags.push("--with-filename".into()),
            "-h" | "--no-filename" => rg_flags.push("--no-filename".into()),
            "-l" | "--files-with-matches" => rg_flags.push("--files-with-matches".into()),
            "-L" | "--files-without-match" => rg_flags.push("--files-without-match".into()),
            "-o" | "--only-matching" => rg_flags.push("--only-matching".into()),
            "-q" | "--quiet" | "--silent" => rg_flags.push("--quiet".into()),
            "-s" | "--no-messages" => rg_flags.push("--no-messages".into()),
            "-a" | "--text" => {
                rg_flags.push("--text".into());
                binary_text_mode = true;
            }
            "-I" | "-U" | "-u" | "--unix-byte-offsets" | "--binary" | "--mmap" | "--no-mmap" => {}
            "--line-buffered" => rg_flags.push("--line-buffered".into()),
            "-m" | "--max-count" => {
                rg_flags.push("--max-count".into());
                rg_flags.push(value);
            }
            "-A" | "--after-context" => {
                rg_flags.push("--after-context".into());
                rg_flags.push(value);
            }
            "-B" | "--before-context" => {
                rg_flags.push("--before-context".into());
                rg_flags.push(value);
            }
            "-C" | "--context" => {
                rg_flags.push("--context".into());
                rg_flags.push(value);
            }
            "--include" => {
                if value.contains('/') {
                    return None;
                }
                includes.push(value);
            }
            "--exclude" => {
                if value.contains('/') {
                    return None;
                }
                excludes.push(value);
            }
            "--exclude-dir" => exclude_dirs.push(value),
            "-d" | "--directories" => {
                if value != "recurse" {
                    return None;
                }
                recursive = true;
            }
            "--binary-files" => match value.as_str() {
                "text" => {
                    rg_flags.push("--text".into());
                    binary_text_mode = true;
                }
                "without-match" => {}
                _ => return None,
            },
            "-Z" | "--null" => rg_flags.push("--null".into()),
            "-b" | "--byte-offset" => rg_flags.push("--byte-offset".into()),
            "--color" | "--colour" => {
                if !matches!(value.as_str(), "auto" | "never") {
                    return None;
                }
            }
            _ => return None,
        }
    }

    let operands: Vec<String> = if !patterns.is_empty() {
        positionals
    } else if !pattern_files.is_empty() {
        if mode != "fixed" {
            return None;
        }
        positionals
    } else if !positionals.is_empty() {
        patterns.push(positionals[0].clone());
        positionals[1..].to_vec()
    } else {
        return None;
    };

    let translated_patterns: Vec<String> = if mode == "fixed" {
        patterns
    } else {
        let mut out = Vec::with_capacity(patterns.len());
        for pat in &patterns {
            let rendered = if mode == "ere" {
                translate_ere_pattern(pat)?
            } else {
                translate_bre_pattern(pat)?
            };
            out.push(rendered);
        }
        out
    };

    if operands.is_empty() && !recursive {
        return None;
    }
    if operands.iter().any(|op| op == "-") {
        return None;
    }
    let resolved_operands: Vec<String> = operands.iter().map(|op| posix_join(cwd, op)).collect();

    Some(ParsedGrepCall {
        rg: rg.to_owned(),
        mode,
        recursive,
        follow,
        binary_text_mode,
        rg_flags,
        includes,
        excludes,
        exclude_dirs,
        pattern_files,
        translated_patterns,
        operands,
        resolved_operands,
    })
}

pub fn translate_grep_to_rg(
    rg: &str,
    program: &str,
    argv: &[String],
    cwd: &str,
    safe_excludes: &[String],
    probed_kinds: Option<&HashMap<String, String>>,
    max_probed_files: usize,
) -> Option<Vec<String>> {
    let parsed = parse_grep_for_rg(rg, program, argv, cwd, safe_excludes)?;
    let mut probed_files = 0usize;
    let mut saw_dir = false;
    for resolved in &parsed.resolved_operands {
        let kind: &str = match probed_kinds {
            Some(map) => map.get(resolved).map(String::as_str).unwrap_or("other"),
            None => default_probe(resolved),
        };
        if matches!(kind, "missing" | "other") {
            return None;
        }
        if kind == "dir" {
            if !parsed.recursive {
                return None;
            }
            saw_dir = true;
            continue;
        }
        probed_files += 1;
        if probed_files > max_probed_files {
            return None;
        }
        if kind == "binary" && !parsed.binary_text_mode {
            return None;
        }
    }

    let mut command = vec![
        parsed.rg,
        "--no-heading".into(),
        "--color=never".into(),
        "--hidden".into(),
    ];
    if parsed.operands.len() > 1 && !saw_dir {
        command.push("--threads=1".into());
    }
    command.extend(parsed.rg_flags);
    if parsed.follow {
        command.push("--follow".into());
    }
    if parsed.mode == "fixed" {
        command.push("--fixed-strings".into());
    }
    for glob in parsed.includes {
        command.push("--glob".into());
        command.push(glob);
    }
    for glob in parsed.excludes {
        command.push("--glob".into());
        command.push(format!("!{glob}"));
    }
    for dirname in parsed.exclude_dirs {
        command.push("--glob".into());
        command.push(format!("!{dirname}/"));
    }
    for path in parsed.pattern_files {
        command.push("--file".into());
        command.push(path);
    }
    for pattern in parsed.translated_patterns {
        command.push("--regexp".into());
        command.push(pattern);
    }
    if !parsed.operands.is_empty() {
        command.push("--".into());
        command.extend(parsed.operands);
    }
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bre_and_ere_translation() {
        assert_eq!(translate_bre_pattern("^def").as_deref(), Some("^def"));
        assert_eq!(translate_bre_pattern("a^b").as_deref(), Some("a\\^b"));
        assert_eq!(translate_bre_pattern("a+b").as_deref(), Some("a\\+b"));
        assert_eq!(translate_bre_pattern("\\(def\\)").as_deref(), Some("(def)"));
        assert_eq!(translate_bre_pattern("*star").as_deref(), Some("\\*star"));
        assert_eq!(translate_bre_pattern("a\\1"), None);
        assert_eq!(translate_bre_pattern("\\<word"), None);
        assert_eq!(translate_ere_pattern("(a|b)+").as_deref(), Some("(a|b)+"));
        assert_eq!(translate_ere_pattern("a\\nb"), None);
    }
}
