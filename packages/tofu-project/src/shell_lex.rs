//! Shell word tokenization, pipeline splitting, expansion/shape classification,
//! privilege/process/runner wrapper parsing, and shell binding substitution.
//!
//! Pure-Rust port of the lexical/wrapper core of `packages/tofu-project/src`.
//! Internal spans `(start, end)` are UTF-8 byte offsets; RPC serialization converts
//! them to Python character offsets via `shlex_compat::byte_to_char_offset`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use crate::command_setup;
use crate::error::{ProjectError, ProjectResult};
use crate::shlex_compat::{posix_basename, posix_realpath, shlex_quote};

pub const MAX_WRAPPER_DEPTH: usize = 8;

pub const READONLY_COMMANDS: &[&str] = &[
    // Search / match
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    // View / page
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "bat",
    // List / stat
    "ls",
    "dir",
    "tree",
    "stat",
    "file",
    "du",
    "df",
    // Find / locate
    "find",
    "fd",
    "fdfind",
    "locate",
    "which",
    "whereis",
    "type",
    // Text processing
    "wc",
    "sort",
    "uniq",
    "cut",
    "tr",
    "sed",
    "column",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "goawk",
    // Compare / hash
    "diff",
    "cmp",
    "comm",
    "md5sum",
    "sha256sum",
    "sha1sum",
    // Shell builtins / info
    "echo",
    "printf",
    "true",
    "false",
    "test",
    "[",
    "env",
    "printenv",
    "whoami",
    "id",
    "hostname",
    "date",
    "cal",
    "uptime",
    "uname",
    "pwd",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    // Process / resource inspection
    "ps",
    "top",
    "htop",
    "free",
    "vmstat",
    "lsof",
    "pgrep",
    // Network (query-only forms)
    "ping",
    "dig",
    "nslookup",
    "host",
    "traceroute",
    // Data format
    "jq",
    "yq",
];

pub fn is_readonly_command(name: &str) -> bool {
    READONLY_COMMANDS.contains(&name)
}

pub const PREFIX_KEYWORDS: &[&str] = &[
    "do", "then", "else", "elif", "if", "while", "until", "!", "{",
];
pub const CLOSING_KEYWORDS: &[&str] = &["done", "fi", "esac", "}"];
pub const PRIV_WRAPPERS: &[&str] = &["sudo", "doas"];
pub const PROCESS_WRAPPERS: &[&str] = &[
    "command", "exec", "nice", "nohup", "stdbuf", "time", "timeout",
];

pub fn env_assignment_guard_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("env_assignment_guard_re"))
}

pub fn shell_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").expect("shell_name_re"))
}

pub fn assignment_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A([A-Za-z_][A-Za-z0-9_]*)=(.*)\z").expect("assign_word_re"))
}

fn wrapper_duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)[smhd]?|inf(?:inity)?)\z")
            .expect("wrapper_duration_re")
    })
}

fn nice_adjustment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:-n-?[0-9]+|--adjustment=-?[0-9]+|--?[0-9]+)\z")
            .expect("nice_adjustment_re")
    })
}

fn stdbuf_mode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:-[ioe].+|--(?:input|output|error)=.+)\z").expect("stdbuf_mode_re")
    })
}

fn timeout_option_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:-[sk].+|--(?:signal|kill-after)=.+)\z").expect("timeout_option_re")
    })
}

fn substitution_untracked_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;&|(])(?:case|esac)(?:[\s;&|)]|$)|<<|(?:^|\s)#")
            .expect("substitution_untracked_re")
    })
}

fn arithmetic_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_]+").expect("arithmetic_word_re"))
}

fn arithmetic_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\$(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]|\{[A-Za-z_][A-Za-z0-9_]*\})")
            .expect("arithmetic_ref_re")
    })
}

fn backtick_unescape_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([\\`$])").expect("backtick_unescape_re"))
}

pub fn mask_quoted_literals(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(command.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if ch == '\\' && !in_single && i + 1 < n {
            if in_double {
                out.push_str("  ");
            } else {
                out.push(ch);
                out.push(chars[i + 1]);
            }
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(' ');
        } else if ch == '"' && !in_single {
            in_double = !in_double;
            out.push(' ');
        } else if in_single || in_double {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellWord {
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub squote: bool,
    pub dquote: bool,
}

pub fn removed_quotes(raw: &str) -> ProjectResult<String> {
    let mut out = String::with_capacity(raw.len());
    let mut byte_idx = 0usize;
    let mut quote: Option<char> = None;
    let n = raw.len();
    while byte_idx < n {
        if quote.is_none() && raw[byte_idx..].starts_with("$'") {
            let next_byte = crate::dangerous_cmd::ansi_c_span(raw, byte_idx, &mut out)
                .ok_or_else(|| ProjectError::value("No closing quotation"))?;
            byte_idx = next_byte;
            continue;
        }
        let Some(ch) = raw[byte_idx..].chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            } else {
                out.push(ch);
            }
            byte_idx += ch_len;
        } else if ch == '\\' {
            let next_start = byte_idx + ch_len;
            if next_start >= n {
                return Err(ProjectError::value("No escaped character"));
            }
            let Some(following) = raw[next_start..].chars().next() else {
                return Err(ProjectError::value("No escaped character"));
            };
            if quote == Some('"') && !matches!(following, '$' | '`' | '"' | '\\' | '\n') {
                out.push(ch);
                byte_idx = next_start;
            } else if following != '\n' {
                out.push(following);
                byte_idx = next_start + following.len_utf8();
            } else {
                byte_idx = next_start + following.len_utf8();
            }
        } else if ch == '"' {
            quote = if quote.is_some() { None } else { Some('"') };
            byte_idx += ch_len;
        } else if ch == '\'' && quote.is_none() {
            quote = Some('\'');
            byte_idx += ch_len;
        } else {
            out.push(ch);
            byte_idx += ch_len;
        }
    }
    if quote.is_some() {
        return Err(ProjectError::value("No closing quotation"));
    }
    Ok(out)
}

pub fn shell_words(s: &str, strict: bool, redirects: bool) -> ProjectResult<Vec<ShellWord>> {
    let mut out = Vec::new();
    let n = s.len();
    let mut i = 0usize;
    while i < n {
        while i < n {
            let ch = s[i..].chars().next().expect("char");
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if i >= n {
            break;
        }
        let start = i;
        let first_ch = s[i..].chars().next().expect("char");
        if redirects && matches!(first_ch, '<' | '>') {
            while i < n && matches!(s.as_bytes()[i], b'<' | b'>') {
                i += 1;
            }
            out.push(ShellWord {
                text: s[start..i].to_owned(),
                start,
                end: i,
                squote: false,
                dquote: false,
            });
            continue;
        }
        let mut quote: Option<char> = None;
        let mut squote = false;
        let mut dquote = false;
        while i < n {
            if quote.is_none() && s[i..].starts_with("$'") {
                squote = true;
                i += 2;
                while i < n {
                    let b = s.as_bytes()[i];
                    if b == b'\\' && i + 1 < n {
                        let next_len = s[i + 1..].chars().next().map_or(0, char::len_utf8);
                        i += 1 + next_len;
                        continue;
                    }
                    if b == b'\'' {
                        i += 1;
                        break;
                    }
                    let cl = s[i..].chars().next().map_or(1, char::len_utf8);
                    i += cl;
                }
                continue;
            }
            let ch = s[i..].chars().next().expect("char");
            let ch_len = ch.len_utf8();
            if quote.is_none() && (ch.is_whitespace() || (redirects && matches!(ch, '<' | '>'))) {
                break;
            }
            if ch == '\\' && quote != Some('\'') {
                let next = s.get(i + 1..).and_then(|rest| rest.chars().next());
                if quote != Some('"')
                    || next.is_some_and(|c| matches!(c, '$' | '`' | '"' | '\\' | '\n'))
                {
                    i += 1 + next.map_or(0, char::len_utf8);
                    continue;
                }
            }
            if matches!(ch, '\'' | '"') {
                if quote.is_none() {
                    quote = Some(ch);
                    if ch == '\'' {
                        squote = true;
                    } else {
                        dquote = true;
                    }
                } else if quote == Some(ch) {
                    quote = None;
                }
            }
            i += ch_len;
        }
        let end = i.min(n);
        let raw = &s[start..end];
        let text = match removed_quotes(raw) {
            Ok(t) => t,
            Err(e) => {
                if strict {
                    return Err(e);
                }
                raw.to_owned()
            }
        };
        out.push(ShellWord {
            text,
            start,
            end,
            squote,
            dquote,
        });
    }
    Ok(out)
}

pub fn command_segment_words(source: &str) -> ProjectResult<Vec<String>> {
    Ok(shell_words(source, true, true)?
        .into_iter()
        .map(|w| w.text)
        .collect())
}

pub fn split_pipeline_spans(cmd: &str, keep_substitutions: bool) -> Vec<(usize, usize)> {
    let substitutions: HashMap<usize, usize> = if keep_substitutions {
        command_substitution_bodies(cmd, false)
            .unwrap_or_default()
            .into_iter()
            .map(|(s, e, _)| (s, e))
            .collect()
    } else {
        HashMap::new()
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    let n = cmd.len();
    while i < n {
        if let Some(&sub_end) = substitutions.get(&i) {
            i = sub_end;
            continue;
        }
        let ch = cmd[i..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\'' && !in_double {
            in_single = !in_single;
            i += 1;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
            i += 1;
        } else if ch == '\\' && i + 1 < n && (in_double || !in_single) {
            let next_ch = cmd[i + 1..].chars().next().expect("char");
            i += 1 + next_ch.len_utf8();
        } else if !in_single && !in_double {
            if matches!(ch, ';' | '\n' | '(' | ')') {
                spans.push((start, i));
                i += 1;
                start = i;
            } else if (ch == '&' && cmd[i..].starts_with("&&"))
                || (ch == '|' && cmd[i..].starts_with("||"))
            {
                spans.push((start, i));
                i += 2;
                start = i;
            } else if ch == '|' {
                spans.push((start, i));
                i += 1;
                start = i;
            } else {
                i += ch_len;
            }
        } else {
            i += ch_len;
        }
    }
    spans.push((start, n));
    spans
        .into_iter()
        .filter(|&(s, e)| !cmd[s..e].trim().is_empty())
        .collect()
}

pub fn split_pipeline(cmd: &str) -> Vec<String> {
    split_pipeline_spans(cmd, false)
        .into_iter()
        .map(|(s, e)| cmd[s..e].trim().to_owned())
        .collect()
}

pub fn pipeline_span_separator(raw: &str) -> (String, bool, bool) {
    let mut operator = raw.replace(['(', ')'], " ").trim().to_owned();
    if operator.is_empty() && raw.contains('\n') {
        operator = ";".to_owned();
    }
    let closes = raw.contains(')');
    let last_open = raw.rfind('(').map(|p| p as isize).unwrap_or(-1);
    let last_close = raw.rfind(')').map(|p| p as isize).unwrap_or(-1);
    let opens = last_open > last_close;
    (operator, closes, opens)
}

fn is_shell_expansion_start(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '_' | '@' | '*' | '#' | '?' | '$' | '!' | '-' | '{' | '(' | '['
        )
}

fn shell_dollar_is_literal(source: &str, byte_idx: usize, quote: Option<char>) -> bool {
    let following = source.get(byte_idx + 1..).and_then(|s| s.chars().next());
    let Some(f) = following else {
        return true;
    };
    !is_shell_expansion_start(f) && !(quote.is_none() && matches!(f, '"' | '\''))
}

pub fn shell_expansion_prefix(
    source: &str,
    pathname: bool,
    literal_dollars: bool,
) -> (String, bool) {
    let mut quote: Option<char> = None;
    let mut prefix = String::new();
    let mut index = 0usize;
    let n = source.len();
    while index < n {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && quote != Some('\'') && index + 1 < n {
            let following = source[index + 1..].chars().next().expect("char");
            if quote != Some('"') || matches!(following, '$' | '`' | '"' | '\\' | '\n') {
                prefix.push(following);
                index += 1 + following.len_utf8();
                continue;
            }
        }
        if matches!(ch, '\'' | '"') {
            if quote.is_none() {
                quote = Some(ch);
                index += 1;
                continue;
            }
            if quote == Some(ch) {
                quote = None;
                index += 1;
                continue;
            }
        }
        let tilde_prefix = ch == '~'
            && (index == 0
                || matches!(
                    source.as_bytes()[index - 1],
                    b' ' | b'\t' | b'\r' | b'\n' | b'=' | b':'
                ));
        let dollar =
            ch == '$' && !(literal_dollars && shell_dollar_is_literal(source, index, quote));
        if (quote != Some('\'') && (ch == '`' || dollar))
            || (pathname
                && quote.is_none()
                && (matches!(ch, '*' | '?' | '[' | ']' | '{' | '}') || tilde_prefix))
        {
            return (prefix, true);
        }
        prefix.push(ch);
        index += ch_len;
    }
    (prefix, quote.is_some())
}

pub fn shell_source_has_expansion(source: &str, pathname: bool) -> bool {
    shell_expansion_prefix(source, pathname, false).1
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WordShape {
    pub computed: bool,
    pub hidden: bool,
    pub multiple: bool,
}

fn brace_expands(raw: &str, start: usize) -> bool {
    let mut quote: Option<char> = None;
    let mut index = start + 1;
    let mut depth = 1usize;
    let n = raw.len();
    while index < n {
        let ch = raw[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && quote != Some('\'') {
            let next_len = raw
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            index += 1 + next_len;
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if quote.is_none() {
            if ch == ',' || raw[index..].starts_with("..") {
                return true;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    return false;
                }
            }
        }
        index += ch_len;
    }
    false
}

fn substitution_end_opt(source: &str, start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut index = start;
    let n = source.len();
    while index < n {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !in_single {
            let next_len = source
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            index += 1 + next_len;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            if ch == '`' {
                let rel = source[index + 1..].find('`')?;
                index = index + 1 + rel;
            } else if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    let body = &source[start..index];
                    return if substitution_untracked_re().is_match(body) {
                        None
                    } else {
                        Some(index)
                    };
                }
            }
        }
        index += ch_len;
    }
    None
}

fn arithmetic_end(source: &str, start: usize) -> Option<usize> {
    let mut depth = 2usize;
    let mut index = start;
    let n = source.len();
    while index < n {
        let ch = source[index..].chars().next().expect("char");
        if matches!(ch, '`' | '\'' | '"' | '\\') || source[index..].starts_with("$(") {
            return None;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += ch.len_utf8();
    }
    None
}

fn expansion_end(raw: &str, index: usize) -> Option<usize> {
    if raw[index..].starts_with('`') {
        let mut close = index + 1;
        while close < raw.len() {
            let ch = raw[close..].chars().next().expect("char");
            if ch == '`' {
                return Some(close + 1);
            }
            if ch == '\\' {
                let nl = raw
                    .get(close + 1..)
                    .and_then(|s| s.chars().next())
                    .map_or(0, char::len_utf8);
                close += 1 + nl;
            } else {
                close += ch.len_utf8();
            }
        }
        return None;
    }
    if raw[index..].starts_with("$((") {
        return arithmetic_end(raw, index + 3);
    }
    if raw[index..].starts_with("$(") {
        return substitution_end_opt(raw, index + 2).map(|c| c + 1);
    }
    raw[index..].find('}').map(|rel| index + rel + 1)
}

pub fn shell_word_shape(raw: &str, ends_segment: bool) -> WordShape {
    let computed = shell_expansion_prefix(raw, true, true).1;
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let mut first: Option<bool> = None;
    let mut splits = false;
    let mut multiple = false;
    let n = raw.len();
    while index < n {
        let ch = raw[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        let mut end = index + ch_len;
        let mut expansion = false;
        let following = raw.get(end..).and_then(|s| s.chars().next());
        if ch == '\\' && quote != Some('\'') {
            end += following.map_or(0, char::len_utf8);
        } else if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
            index = end;
            continue;
        } else if quote != Some('\'')
            && (ch == '`' || (ch == '$' && following.is_some_and(|f| matches!(f, '(' | '{'))))
        {
            expansion = true;
            let close = expansion_end(raw, index);
            let close_pos = close.unwrap_or(n);
            splits = splits
                || quote.is_none()
                || (following == Some('{') && raw[index..close_pos].contains('@'));
            if close.is_none() {
                multiple = true;
                splits = true;
            }
            end = close_pos;
        } else if quote != Some('\'') && ch == '$' {
            if quote.is_none() && following.is_some_and(|f| matches!(f, '"' | '\'')) {
                expansion = true;
            } else if following.is_some_and(is_shell_expansion_start) {
                expansion = true;
                splits = splits || quote.is_none() || following == Some('@');
            } else if quote.is_none() && ends_segment && following.is_none() {
                expansion = true;
                splits = true;
            }
        } else if quote.is_none()
            && (matches!(ch, '*' | '?' | '[') || (ch == '{' && brace_expands(raw, index)))
        {
            expansion = true;
            multiple = true;
        }
        if first.is_none() {
            first = Some(expansion);
        }
        index = end;
    }
    WordShape {
        computed: computed || splits,
        hidden: first.unwrap_or(false) || splits,
        multiple: multiple || splits,
    }
}

pub fn command_segment_word_shapes(source: &str) -> ProjectResult<Vec<WordShape>> {
    let words = shell_words(source, true, true)?;
    let end = source.trim_end().len();
    let mut shapes = Vec::with_capacity(words.len());
    let mut target = false;
    for word in words {
        let raw = &source[word.start..word.end];
        let mut shape = shell_word_shape(raw, word.end >= end);
        let operator = raw == word.text && (raw.starts_with('<') || raw.starts_with('>'));
        if operator || target {
            shape.hidden = false;
            shape.multiple = false;
        }
        shapes.push(shape);
        target = operator;
    }
    Ok(shapes)
}

pub fn shell_arithmetic_is_flat(interpreter: &str) -> bool {
    let resolved = if Path::new(interpreter).is_absolute() {
        Some(interpreter.to_owned())
    } else {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths).find_map(|dir| {
                let candidate = dir.join(interpreter);
                if candidate.is_file() {
                    Some(candidate.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
        })
    };
    let Some(path) = resolved else {
        return false;
    };
    posix_basename(&posix_realpath(&path)) == "dash"
}

fn is_arith_op_char(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t'
            | '+'
            | '-'
            | '*'
            | '/'
            | '%'
            | '<'
            | '>'
            | '='
            | '!'
            | '~'
            | '^'
            | '&'
            | '|'
            | '?'
            | ':'
            | ','
    )
}

fn inert_arithmetic_end(source: &str, start: usize) -> Option<usize> {
    let mut index = start + 3;
    let mut depth = 0usize;
    let mut variables = false;
    let n = source.len();
    while index < n {
        let rest = &source[index..];
        let ch = rest.chars().next().expect("char");
        let word = arithmetic_word_re().find(rest);
        if ch == '$' || (word.is_some() && !ch.is_ascii_digit()) {
            let matched = word.or_else(|| arithmetic_ref_re().find(rest))?;
            index += matched.end();
            variables = true;
            continue;
        }
        if let Some(m) = word {
            index += m.end();
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            if depth == 0 {
                if !rest.starts_with("))") {
                    return None;
                }
                if variables && !shell_arithmetic_is_flat("/bin/sh") {
                    return None;
                }
                return Some(index + 2);
            }
            depth -= 1;
        } else if !is_arith_op_char(ch) {
            return None;
        }
        index += ch.len_utf8();
    }
    None
}

pub fn command_substitution_bodies(
    source: &str,
    quoted_only: bool,
) -> Option<Vec<(usize, usize, String)>> {
    let mut bodies = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    let length = source.len();
    while index < length {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !in_single {
            let nl = source
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            index += 1 + nl;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && ch == '`' {
            let mut end = index + 1;
            while end < length {
                let ec = source[end..].chars().next().expect("char");
                if ec == '`' {
                    break;
                }
                if ec == '\\' {
                    let nl = source
                        .get(end + 1..)
                        .and_then(|s| s.chars().next())
                        .map_or(0, char::len_utf8);
                    end += 1 + nl;
                } else {
                    end += ec.len_utf8();
                }
            }
            if end >= length {
                return None;
            }
            let raw = &source[index + 1..end];
            if (in_double && raw.contains("\\\"")) || substitution_untracked_re().is_match(raw) {
                return None;
            }
            let unescaped = backtick_unescape_re().replace_all(raw, "$1").into_owned();
            bodies.push((index, end + 1, unescaped));
            index = end + 1;
            continue;
        } else if !in_single && source[index..].starts_with("$(") {
            if source[index..].starts_with("$((") {
                let end = arithmetic_end(source, index + 3)?;
                index = end;
                continue;
            }
            let end = substitution_end_opt(source, index + 2)?;
            if in_double || !quoted_only {
                bodies.push((index, end + 1, source[index + 2..end].to_owned()));
            }
            index = end + 1;
            continue;
        }
        index += ch_len;
    }
    if in_single || in_double {
        None
    } else {
        Some(bodies)
    }
}

pub fn command_segment_executes_substitution(source: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    let length = source.len();
    while index < length {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !in_single && index + 1 < length {
            let nl = source
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            index += 1 + nl;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single {
            let following = source.get(index + ch_len..).and_then(|s| s.chars().next());
            if ch == '$' && source[index..].starts_with("$((") {
                let Some(end) = inert_arithmetic_end(source, index) else {
                    return true;
                };
                index = end;
                continue;
            }
            if ch == '`' || (ch == '$' && following == Some('(')) {
                return true;
            }
            if !in_double && matches!(ch, '<' | '>') && following == Some('(') {
                return true;
            }
        }
        index += ch_len;
    }
    false
}

pub fn command_segment_dynamic_kinds(source: &str) -> BTreeSet<String> {
    let mut kinds = BTreeSet::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    let length = source.len();
    while index < length {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !in_single && index + 1 < length {
            let nl = source
                .get(index + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            index += 1 + nl;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            index += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            index += 1;
            continue;
        }
        if !in_single {
            if matches!(ch, '$' | '`') {
                kinds.insert("substitution".into());
            } else if !in_double {
                match ch {
                    '*' | '?' | '[' => {
                        kinds.insert("glob".into());
                    }
                    '{' | '}' => {
                        kinds.insert("brace".into());
                    }
                    '<' => {
                        if source.as_bytes().get(index + 1) == Some(&b'<') {
                            kinds.insert("heredoc".into());
                            index += 2;
                            continue;
                        }
                        kinds.insert("redirect_in".into());
                    }
                    '>' => {
                        kinds.insert("redirect_out".into());
                    }
                    ';' | '&' | '|' | '(' | ')' | '\n' | '\r' => {
                        kinds.insert("control".into());
                    }
                    '#' => {
                        kinds.insert("comment".into());
                    }
                    _ => {}
                }
            }
        }
        index += ch_len;
    }
    kinds
}

pub fn has_unquoted_shell_metachars(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    let n = cmd.len();
    while i < n {
        let ch = cmd[i..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && !in_single && i + 1 < n {
            let nl = cmd
                .get(i + 1..)
                .and_then(|s| s.chars().next())
                .map_or(0, char::len_utf8);
            i += 1 + nl;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            if matches!(ch, '|' | ';' | '&' | '<' | '>' | '`') {
                return true;
            }
            if ch == '$' && cmd.as_bytes().get(i + 1) == Some(&b'(') {
                return true;
            }
        }
        i += ch_len;
    }
    false
}

// ── Output targets & discardable redirect split ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandTargets {
    pub words: Vec<String>,
    pub targets: Vec<String>,
    pub complete: bool,
    pub program_text: Vec<String>,
    pub word_indices: Vec<usize>,
}

pub fn command_segment_output_targets(source: &str) -> CommandTargets {
    let Ok(tokens) = shell_words(source, true, true) else {
        return CommandTargets {
            words: Vec::new(),
            targets: Vec::new(),
            complete: false,
            program_text: Vec::new(),
            word_indices: Vec::new(),
        };
    };
    let mut words: Vec<String> = Vec::new();
    let mut redirects: Vec<String> = Vec::new();
    let mut kept: Vec<usize> = Vec::new();
    let mut complete = true;
    let mut index = 0usize;
    while index < tokens.len() {
        let word = &tokens[index];
        let token = word.text.as_str();
        let raw = &source[word.start..word.end];
        if raw == token && matches!(token, ">" | ">>" | "<" | "<<" | "<<<" | "<>") {
            if index > 0
                && words
                    .last()
                    .is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()))
                && tokens[index - 1].end == word.start
                && source[tokens[index - 1].start..word.start]
                    .chars()
                    .all(|c| c.is_ascii_digit())
            {
                words.pop();
                kept.pop();
            }
            if index + 1 >= tokens.len() {
                return CommandTargets {
                    words,
                    targets: redirects,
                    complete: false,
                    program_text: Vec::new(),
                    word_indices: kept,
                };
            }
            let value_word = &tokens[index + 1];
            let value = value_word.text.as_str();
            let value_source = &source[value_word.start..value_word.end];
            if matches!(token, ">" | ">>" | "<>") {
                if value_source.starts_with('&') {
                    if token != ">" || !matches!(value_source, "&1" | "&2" | "&-") {
                        complete = false;
                    }
                } else if value != "/dev/null" {
                    redirects.push(value.to_owned());
                    if shell_source_has_expansion(value_source, true) {
                        complete = false;
                    }
                }
            }
            index += 2;
        } else if raw == token && (token.starts_with('>') || token.starts_with('<')) {
            return CommandTargets {
                words,
                targets: redirects,
                complete: false,
                program_text: Vec::new(),
                word_indices: kept,
            };
        } else {
            words.push(token.to_owned());
            kept.push(index);
            index += 1;
        }
    }
    CommandTargets {
        words,
        targets: redirects,
        complete,
        program_text: Vec::new(),
        word_indices: kept,
    }
}

pub fn command_segment_discardable_redirect_split(source: &str) -> Option<(String, String)> {
    if source.trim().is_empty() || source.contains('\n') || source.contains('\r') {
        return None;
    }
    let outputs = command_segment_output_targets(source);
    if !outputs.complete || !outputs.targets.is_empty() || outputs.words.is_empty() {
        return None;
    }
    let tokens = shell_words(source, true, true).ok()?;
    let first = tokens.iter().position(|tok| {
        matches!(tok.text.as_str(), ">" | ">>" | "<>")
            && &source[tok.start..tok.end] == tok.text.as_str()
    })?;
    let mut split_at = tokens[first].start;
    if first > 0
        && !tokens[first - 1].text.is_empty()
        && tokens[first - 1].text.chars().all(|c| c.is_ascii_digit())
        && tokens[first - 1].end == split_at
    {
        split_at = tokens[first - 1].start;
    }
    let core = source[..split_at].trim();
    let suffix = source[split_at..].trim();
    if core.is_empty() || suffix.is_empty() || core.contains('\n') || suffix.contains('<') {
        return None;
    }
    let tail = command_segment_output_targets(suffix);
    if !tail.complete || !tail.targets.is_empty() || !tail.words.is_empty() {
        return None;
    }
    Some((core.to_owned(), suffix.to_owned()))
}

// ── Control flow peeling ────────────────────────────────────────────────

pub fn control_flow_view(segment: &str) -> Option<String> {
    let tokens = shell_words(segment, true, true).ok()?;
    if tokens.is_empty() {
        return None;
    }
    let keyword = tokens[0].text.as_str();
    if &segment[tokens[0].start..tokens[0].end] != keyword {
        return None;
    }
    if PREFIX_KEYWORDS.contains(&keyword) {
        return Some(if tokens.len() > 1 {
            segment[tokens[1].start..].trim().to_owned()
        } else {
            String::new()
        });
    }
    if !CLOSING_KEYWORDS.contains(&keyword) && !matches!(keyword, "for" | "select" | "case") {
        return None;
    }
    if command_segment_executes_substitution(segment) {
        return None;
    }
    let outputs = command_segment_output_targets(segment);
    if !outputs.complete || !outputs.targets.is_empty() {
        return None;
    }
    let words = &outputs.words;
    if CLOSING_KEYWORDS.contains(&keyword) {
        return (words.len() == 1 && words[0] == keyword).then(String::new);
    }
    if keyword == "case" {
        return (words.len() >= 3 && words.last().map(String::as_str) == Some("in"))
            .then(String::new);
    }
    if words.len() >= 2
        && shell_name_re().is_match(&words[1])
        && (words.len() == 2 || words[2] == "in")
    {
        return Some(String::new());
    }
    None
}

pub fn peeled_command(segment: &str) -> String {
    let mut cur = segment.to_owned();
    for _ in 0..16 {
        match control_flow_view(&cur) {
            None => return cur,
            Some(body) if body.is_empty() => return String::new(),
            Some(body) => cur = body,
        }
    }
    cur
}

// ── Wrappers & runners ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RunnerGrammar {
    pub short: HashMap<char, char>,
    pub long: HashMap<String, (String, char)>,
    pub permute: bool,
}

pub fn make_runner_grammar(short_spec: &str, long_specs: &[&str], permute: bool) -> RunnerGrammar {
    let mut short = HashMap::new();
    for (kind, chars) in ['f', 'v', 'o'].into_iter().zip(short_spec.split('|')) {
        for ch in chars.chars() {
            short.insert(ch, kind);
        }
    }
    let mut long = HashMap::new();
    for &spec in long_specs {
        let (name, rest) = match spec.split_once(':') {
            Some((n, r)) => (n, r),
            None => (spec, ""),
        };
        let (key, kind_str) = match rest.split_once('/') {
            Some((k, ks)) => (k, ks),
            None => (rest, ""),
        };
        let k = if key.is_empty() { name } else { key };
        let kind = kind_str.chars().next().unwrap_or('f');
        long.insert(name.to_owned(), (k.to_owned(), kind));
    }
    RunnerGrammar {
        short,
        long,
        permute,
    }
}

pub fn runner_options(
    words: &[String],
    grammar: &RunnerGrammar,
    start: usize,
) -> Option<(HashMap<String, String>, Vec<usize>)> {
    let mut options: HashMap<String, String> = HashMap::new();
    let mut operands: Vec<usize> = Vec::new();
    let mut index = start;
    while index < words.len() {
        let word = &words[index];
        if word == "--" {
            operands.extend(index + 1..words.len());
            break;
        }
        if !word.starts_with('-') || word == "-" {
            if !grammar.permute {
                operands.extend(index..words.len());
                break;
            }
            operands.push(index);
            index += 1;
            continue;
        }
        if let Some(long_part) = word.strip_prefix("--") {
            let (name, equals, mut value) = match long_part.split_once('=') {
                Some((n, v)) => (n, true, v.to_owned()),
                None => (long_part, false, String::new()),
            };
            let (key, kind) = grammar.long.get(name)?;
            if equals && *kind == 'f' {
                return None;
            }
            if *kind == 'v' && !equals {
                index += 1;
                if index >= words.len() {
                    return None;
                }
                value = words[index].clone();
            }
            options.insert(key.clone(), value);
            index += 1;
            continue;
        }
        let chars: Vec<char> = word.chars().collect();
        for offset in 1..chars.len() {
            let letter = chars[offset];
            let &kind = grammar.short.get(&letter)?;
            if kind == 'f' {
                options.insert(letter.to_string(), String::new());
                continue;
            }
            let mut value: String = chars[offset + 1..].iter().collect();
            if kind == 'v' && value.is_empty() {
                index += 1;
                if index >= words.len() {
                    return None;
                }
                value = words[index].clone();
            }
            options.insert(letter.to_string(), value);
            break;
        }
        index += 1;
    }
    Some((options, operands))
}

fn privilege_grammar(head: &str) -> &'static RunnerGrammar {
    static SUDO: OnceLock<RunnerGrammar> = OnceLock::new();
    static DOAS: OnceLock<RunnerGrammar> = OnceLock::new();
    if head == "sudo" {
        SUDO.get_or_init(|| {
            make_runner_grammar(
                "ABbEeHiKklnPSsVv|aCcDgpRrTtUu|h",
                &[
                    "askpass:A",
                    "auth-type:a/v",
                    "background:b",
                    "bell:B",
                    "close-from:C/v",
                    "login-class:c/v",
                    "chdir:D/v",
                    "preserve-env:E/o",
                    "edit:e",
                    "group:g/v",
                    "set-home:H",
                    "help",
                    "host:/v",
                    "login:i",
                    "remove-timestamp:K",
                    "reset-timestamp:k",
                    "list:l",
                    "non-interactive:n",
                    "preserve-groups:P",
                    "prompt:p/v",
                    "chroot:R/v",
                    "role:r/v",
                    "stdin:S",
                    "shell:s",
                    "type:t/v",
                    "command-timeout:T/v",
                    "other-user:U/v",
                    "user:u/v",
                    "version:V",
                    "validate:v",
                ],
                false,
            )
        })
    } else {
        DOAS.get_or_init(|| make_runner_grammar("Lns|aCu", &[], false))
    }
}

pub fn privilege_wrapper_parse(words: &[String], strict: bool) -> Option<(usize, usize)> {
    let head = posix_basename(&words[0]);
    let sudo = head == "sudo";
    let grammar = privilege_grammar(head);
    let is_assign =
        |word: &str| sudo && word.contains('=') && !word.starts_with('/') && !word.starts_with('-');

    let mut environment: Option<usize> = None;
    let mut index = 1usize;
    while index < words.len() {
        let word = &words[index];
        if word == "--" {
            return Some((index + 1, index + 1));
        }
        if word == "-" || !word.starts_with('-') {
            if !is_assign(word) {
                break;
            }
            if !env_assignment_guard_re().is_match(word) {
                environment = None;
            } else if environment.is_none() {
                environment = Some(index);
            }
            index += 1;
            continue;
        }
        environment = None;
        index += 1;
        if let Some(long_part) = word.strip_prefix("--") {
            let (name, equals) = match long_part.split_once('=') {
                Some((n, _)) => (n, true),
                None => (long_part, false),
            };
            let kind = grammar.long.get(name).map(|(_, k)| *k);
            if kind.is_none() || (equals && kind == Some('f')) {
                if strict {
                    return None;
                }
            } else if kind == Some('v') && !equals {
                if index >= words.len() {
                    return if strict { None } else { Some((index, index)) };
                }
                index += 1;
            }
            continue;
        }
        let chars: Vec<char> = word.chars().collect();
        for offset in 1..chars.len() {
            let kind = grammar.short.get(&chars[offset]).copied();
            if kind.is_none() && strict {
                return None;
            }
            if matches!(kind, None | Some('f')) {
                continue;
            }
            if offset + 1 == chars.len() {
                if kind == Some('v') {
                    if index >= words.len() {
                        return if strict { None } else { Some((index, index)) };
                    }
                    index += 1;
                } else if word == "-h"
                    && index < words.len()
                    && !words[index].starts_with('-')
                    && !is_assign(&words[index])
                {
                    index += 1;
                }
            }
            break;
        }
    }
    match environment {
        None => Some((index, index)),
        Some(_) if index == words.len() => Some((index, index)),
        Some(env_idx) => Some((env_idx, index)),
    }
}

pub fn unwrap_command_parts(parts: &[String]) -> Vec<String> {
    if parts.is_empty() || !PRIV_WRAPPERS.contains(&posix_basename(&parts[0])) {
        return parts.to_vec();
    }
    let (env_idx, _) = privilege_wrapper_parse(parts, false).unwrap_or((0, 0));
    parts[env_idx.min(parts.len())..].to_vec()
}

pub fn process_wrapper_operand(words: &[String], index: usize) -> Option<usize> {
    if index >= words.len() {
        return None;
    }
    let name = posix_basename(&words[index]);
    if !PROCESS_WRAPPERS.contains(&name) {
        return None;
    }
    let mut position = index + 1;
    let is_opt = |pos: usize| pos < words.len() && words[pos].starts_with('-') && words[pos] != "-";
    match name {
        "timeout" => {
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if matches!(word, "-s" | "--signal" | "-k" | "--kill-after") {
                    position += 2;
                } else if matches!(
                    word,
                    "--preserve-status" | "--foreground" | "-v" | "--verbose"
                ) || timeout_option_re().is_match(word)
                {
                    position += 1;
                } else {
                    return None;
                }
            }
            if position >= words.len() || !wrapper_duration_re().is_match(&words[position]) {
                return None;
            }
            position += 1;
        }
        "nice" => {
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if matches!(word, "-n" | "--adjustment") {
                    position += 2;
                } else if nice_adjustment_re().is_match(word) {
                    position += 1;
                } else {
                    return None;
                }
            }
        }
        "stdbuf" => {
            let mut modes = 0usize;
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if matches!(
                    word,
                    "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
                ) {
                    position += 2;
                } else if stdbuf_mode_re().is_match(word) {
                    position += 1;
                } else {
                    return None;
                }
                modes += 1;
            }
            if modes == 0 {
                return None;
            }
        }
        "time" => {
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if matches!(
                    word,
                    "-p" | "--portability" | "-v" | "--verbose" | "-q" | "--quiet"
                ) {
                    position += 1;
                } else if matches!(word, "-f" | "--format") {
                    position += 2;
                } else if word.starts_with("--format=") {
                    position += 1;
                } else {
                    return None;
                }
            }
        }
        "nohup" => {
            if is_opt(position) {
                if words[position] != "--" {
                    return None;
                }
                position += 1;
            }
        }
        "command" => {
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if word[1..].chars().any(|c| c != 'p') {
                    return None;
                }
                position += 1;
            }
        }
        _ => {
            // exec
            while is_opt(position) {
                let word = words[position].as_str();
                if word == "--" {
                    position += 1;
                    break;
                }
                if word == "-a" {
                    position += 2;
                } else if word == "-l" {
                    position += 1;
                } else {
                    return None;
                }
            }
        }
    }
    (position < words.len()).then_some(position)
}

pub fn unwrap_process_wrappers(words: &[String]) -> Vec<String> {
    let mut cur = words.to_vec();
    for _ in 0..MAX_WRAPPER_DEPTH {
        cur = unwrap_command_parts(&cur);
        let Some(op) = process_wrapper_operand(&cur, 0) else {
            break;
        };
        cur = cur[op..].to_vec();
    }
    cur
}

pub fn env_operand(words: &[String], mut index: usize) -> Option<usize> {
    index += 1;
    while index < words.len() {
        let word = words[index].as_str();
        if word == "--" {
            index += 1;
            break;
        }
        if matches!(word, "-i" | "--ignore-environment" | "-0" | "--null") {
            index += 1;
            continue;
        }
        if matches!(word, "-u" | "--unset" | "-C" | "--chdir") {
            index += 2;
            continue;
        }
        if word.starts_with("--unset=") || word.starts_with("--chdir=") {
            index += 1;
            continue;
        }
        if matches!(word, "-S" | "--split-string") {
            return None;
        }
        if word.starts_with('-') {
            return None;
        }
        if env_assignment_guard_re().is_match(word) {
            index += 1;
            continue;
        }
        break;
    }
    (index < words.len()).then_some(index)
}

pub fn command_segment_wrapper_view(source: &str) -> String {
    if source.is_empty() {
        return String::new();
    }
    let Ok(words) = shell_words(source, true, true) else {
        return source.to_owned();
    };
    let texts: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
    let mut index = 0usize;
    while index < texts.len() && env_assignment_guard_re().is_match(&texts[index]) {
        index += 1;
    }
    let mut unwrapped = false;
    for _ in 0..MAX_WRAPPER_DEPTH {
        if index >= texts.len() {
            break;
        }
        let operand = if posix_basename(&texts[index]) == "env" {
            env_operand(&texts, index)
        } else {
            process_wrapper_operand(&texts, index)
        };
        let Some(next_idx) = operand else {
            break;
        };
        index = next_idx;
        unwrapped = true;
    }
    if !unwrapped || index >= words.len() {
        return source.to_owned();
    }
    source[words[index].start..].to_owned()
}

// ── Shell bindings substitution ─────────────────────────────────────────

pub fn substitute_shell_bindings(source: &str, bindings: &BTreeMap<String, String>) -> String {
    if bindings.is_empty() || !source.contains('$') {
        return source.to_owned();
    }
    let mut output = String::with_capacity(source.len());
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let n = source.len();
    while index < n {
        let ch = source[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && quote != Some('\'') {
            let end = if index + 1 < n {
                let nxt = source[index + 1..].chars().next().expect("char");
                index + 1 + nxt.len_utf8()
            } else {
                n
            };
            output.push_str(&source[index..end]);
            index = end;
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            output.push(ch);
            quote = if quote.is_some() { None } else { Some(ch) };
            index += 1;
            continue;
        }
        if quote != Some('\'') && ch == '`' {
            match source[index + 1..].find('`') {
                None => {
                    output.push_str(&source[index..]);
                    break;
                }
                Some(rel) => {
                    let end = index + 1 + rel + 1;
                    output.push_str(&source[index..end]);
                    index = end;
                    continue;
                }
            }
        }
        if quote != Some('\'') && source[index..].starts_with("$(") {
            match command_setup::substitution_end(source, index) {
                Err(_) => {
                    output.push_str(&source[index..]);
                    break;
                }
                Ok(end) => {
                    output.push_str(&source[index..end]);
                    index = end;
                    continue;
                }
            }
        }
        if quote != Some('\'') && ch == '$' {
            if let Some(caps) = command_setup::reference_re().captures(&source[index..]) {
                if let Some(m) = caps.get(0) {
                    if m.start() == 0 {
                        let name = caps
                            .get(1)
                            .or_else(|| caps.get(2))
                            .map(|g| g.as_str())
                            .unwrap_or("");
                        if let Some(val) = bindings.get(name) {
                            let rendered = if quote == Some('"') {
                                val.replace('\\', "\\\\")
                                    .replace('"', "\\\"")
                                    .replace('$', "\\$")
                                    .replace('`', "\\`")
                            } else {
                                shlex_quote(val)
                            };
                            output.push_str(&rendered);
                            index += m.end();
                            continue;
                        }
                    }
                }
            }
        }
        output.push(ch);
        index += ch_len;
    }
    output
}

pub fn shell_bindings_after(
    source: &str,
    bindings: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut result = bindings.clone();
    let outputs = command_segment_output_targets(source);
    if !outputs.complete {
        return result;
    }
    let words = &outputs.words;
    let mut index = 0usize;
    while index < words.len() && env_assignment_guard_re().is_match(&words[index]) {
        index += 1;
    }
    let mut assignments: Vec<&str> = words[..index].iter().map(String::as_str).collect();
    let rest = &words[index..];
    if !rest.is_empty() {
        let head = posix_basename(&rest[0]);
        if head == "unset" {
            for word in &rest[1..] {
                if shell_name_re().is_match(word) {
                    result.remove(word);
                }
            }
            return result;
        }
        if !matches!(head, "export" | "readonly") {
            return result;
        }
        assignments = rest[1..]
            .iter()
            .map(String::as_str)
            .filter(|w| assignment_word_re().is_match(w))
            .collect();
    }
    for word in assignments {
        if let Some(caps) = assignment_word_re().captures(word) {
            let name = caps.get(1).expect("name").as_str().to_owned();
            let raw_val = caps.get(2).expect("val").as_str();
            let value = substitute_shell_bindings(raw_val, &result);
            if value.is_empty() || value.contains('$') || value.contains('`') {
                continue;
            }
            result.insert(name, value);
        }
    }
    result
}

/// Deduplicate preserving insertion order (like Python `dict.fromkeys`).
pub fn dedupe_order(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn shell_words_removed_quotes_and_mask_quoted_literals_preserve_boundaries() {
        assert_eq!(removed_quotes("'hello world'").unwrap(), "hello world");
        assert_eq!(removed_quotes("\"a\\\"b\"").unwrap(), "a\"b");
        assert_eq!(removed_quotes("a\\ b").unwrap(), "a b");
        assert!(matches!(
            removed_quotes("'unterminated"),
            Err(ProjectError::Value(ref msg)) if !msg.is_empty()
        ));

        let words = shell_words("echo 'a | b' > out.txt", true, true).unwrap();
        let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, vec!["echo", "a | b", ">", "out.txt"]);

        let masked = mask_quoted_literals("echo 'a | b > c' && ls");
        assert_eq!(
            masked.chars().count(),
            "echo 'a | b > c' && ls".chars().count()
        );
        assert!(!masked.contains('|'));
        assert!(!masked.contains('>'));
        assert!(masked.contains("&& ls"));

        // Quoted pipe is not split; unquoted pipeline operators split cleanly
        let segs = split_pipeline("echo 'a | b' | grep a && wc -l");
        assert_eq!(segs, vec!["echo 'a | b'", "grep a", "wc -l"]);
    }

    #[test]
    fn substitutions_dynamic_kinds_and_output_targets_are_extracted_precisely() {
        let bodies =
            command_substitution_bodies("echo $(git rev-parse HEAD) `pwd`", false).unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0].2, "git rev-parse HEAD");
        assert_eq!(bodies[1].2, "pwd");

        assert!(command_segment_executes_substitution("echo $(date)"));
        assert!(!command_segment_executes_substitution("echo '$(date)'"));

        let dyn_kinds = command_segment_dynamic_kinds("cat <<'EOF' | grep $(x)\nhi\nEOF");
        assert!(dyn_kinds.contains("heredoc"), "{dyn_kinds:?}");
        assert!(dyn_kinds.contains("substitution"), "{dyn_kinds:?}");
        assert!(dyn_kinds.contains("control"), "{dyn_kinds:?}");

        assert!(has_unquoted_shell_metachars("a && b"));
        assert!(!has_unquoted_shell_metachars("echo 'a && b'"));

        let out = command_segment_output_targets("echo hi > a.txt 2>> err.log");
        assert!(out.complete);
        assert_eq!(out.words, vec!["echo", "hi"]);
        assert_eq!(out.targets, vec!["a.txt", "err.log"]);

        let discard = command_segment_discardable_redirect_split("git status 2>/dev/null");
        assert_eq!(
            discard,
            Some(("git status".to_owned(), "2>/dev/null".to_owned()))
        );
    }

    #[test]
    fn wrappers_env_and_shell_bindings_substitution_behave_consistently() {
        assert_eq!(
            privilege_wrapper_parse(&vec_s(&["sudo", "-u", "root", "git", "status"]), true),
            Some((3, 3))
        );
        assert_eq!(
            privilege_wrapper_parse(
                &vec_s(&["sudo", "-u", "root", "FOO=1", "git", "status"]),
                true
            ),
            Some((3, 4))
        );
        assert_eq!(
            env_operand(&vec_s(&["env", "-u", "FOO", "BAR=1", "cargo", "test"]), 0),
            Some(4)
        );
        assert_eq!(
            unwrap_process_wrappers(&vec_s(&["timeout", "10", "nice", "-n", "5", "ls", "-la"])),
            vec_s(&["ls", "-la"])
        );
        assert_eq!(
            unwrap_command_parts(&vec_s(&["sudo", "-u", "root", "git", "diff"])),
            vec_s(&["git", "diff"])
        );
        assert_eq!(
            unwrap_command_parts(&vec_s(&["sudo", "env", "A=1", "git", "diff"])),
            vec_s(&["env", "A=1", "git", "diff"])
        );

        let mut bindings = BTreeMap::new();
        bindings = shell_bindings_after("DIR=packages/tofu-project", &bindings);
        assert_eq!(
            bindings.get("DIR").map(String::as_str),
            Some("packages/tofu-project")
        );
        bindings = shell_bindings_after("export SUB=$DIR/src", &bindings);
        assert_eq!(
            bindings.get("SUB").map(String::as_str),
            Some("packages/tofu-project/src")
        );
        assert_eq!(
            substitute_shell_bindings("ls \"$SUB\" '$SUB'", &bindings),
            "ls \"packages/tofu-project/src\" '$SUB'"
        );
        bindings = shell_bindings_after("unset DIR", &bindings);
        assert!(!bindings.contains_key("DIR"));
        assert!(bindings.contains_key("SUB"));

        assert_eq!(
            dedupe_order(["b", "a", "b", "c", "a"].into_iter().map(String::from)),
            vec_s(&["b", "a", "c"])
        );
    }
}
