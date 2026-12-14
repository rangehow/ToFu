//! Pure-Rust port of the literal shell-state abstract interpreter,
//! catastrophic-delete guard, and shared delete-target resolver from
//! `packages/tofu-project/src` (lines 3526–6729).

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

use crate::command_structure::{
    control_structure, parse_shell_structure, AndOr, CompoundParts, ControlNode, Pipeline,
    ShellItem,
};
use crate::dangerous_cmd::{
    ansi_c_span, literal_command_word, program_views, shell_source_scripts, shell_string_script,
    stdin_shell_stage, stdin_texts, trap_action, ProgramView, ProgramViews,
};
use crate::shell_lex::{shell_source_has_expansion, shell_words};
use crate::shlex_compat::{
    checkout_chain, fnmatchcase, lexists, posix_basename, posix_dirname, posix_glob, posix_join,
    posix_normpath, posix_realpath,
};

const DELETE_BINDING_CAP: usize = 8;
const CWD_CAP: usize = 8;
const GLOB_MARK: &str = "\x00glob";
const DEFAULT_IFS: &str = " \t\n";

const DELETE_COMMANDS: &[&str] = &["rm", "rmdir", "unlink"];
const DECLARATION_BUILTINS: &[&str] = &["export", "readonly", "declare", "typeset", "local"];
const SPECIAL_BUILTINS: &[&str] = &[
    ":", ".", "break", "continue", "eval", "exec", "exit", "export", "readonly", "return", "set",
    "shift", "times", "trap", "unset",
];
const FOREIGN_FILESYSTEM_RUNNERS: &[&str] = &[
    "ssh", "chroot", "nsenter", "unshare", "docker", "podman", "kubectl",
];
const SHELL_CALLED_FUNCTIONS: &[&str] = &["command_not_found_handle", "command_not_found_handler"];
const UNPAIRED_SYNTAX: &[&str] = &[
    "{", "}", "!", "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "time",
];

// Longest first, so `:-` wins over `:`, `##` over `#`, `//` over `/`.
const PARAMETER_OPERATORS: &[&str] = &[
    ":-", ":=", ":?", ":+", "-", "=", "?", "+", "##", "#", "%%", "%", "//", "/#", "/%", "/", "^^",
    "^", ",,", ",", "@", ":",
];

fn assignment_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A([A-Za-z_][A-Za-z0-9_]*)(\+?)=").expect("assignment_word_re"))
}

fn shell_identifier_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("shell_identifier_re"))
}

fn shell_identifier_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").expect("shell_identifier_full_re"))
}

fn referenced_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)").expect("referenced_name_re"))
}

fn parameter_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*#?$!0-])").expect("parameter_name_re")
    })
}

fn default_assignment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*):?=").expect("default_assignment_re")
    })
}

fn output_redirect_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:([0-9]+)|&)?(?:>>?|>\||<>|>&)\z").expect("output_redirect_re")
    })
}

fn brace_sequence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\A(?:(-?[0-9]+)\.\.(-?[0-9]+)(?:\.\.(-?[0-9]+))?|([A-Za-z])\.\.([A-Za-z])(?:\.\.(-?[0-9]+))?)\z",
        )
        .expect("brace_sequence_re")
    })
}

fn echo_flag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[neE]+\z").expect("echo_flag_re"))
}

fn pushd_stack_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[+-][0-9]+\z").expect("pushd_stack_arg_re"))
}

fn alias_name_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\A[^\s'"\\$`=<>|&;()]+\z"#).expect("alias_name_full_re"))
}

fn substitution_untracked_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<<|(?:^|\s)#").expect("sub_untracked"))
}

fn has_untracked_substitution(body: &str) -> bool {
    if substitution_untracked_re().is_match(body) {
        return true;
    }
    // Check `(?:^|[\s;&|(])(?:case|esac)(?=[\s;&|)]|$)` without lookahead.
    let bytes = body.as_bytes();
    for kw in ["case", "esac"] {
        let mut search_from = 0usize;
        while let Some(rel) = body[search_from..].find(kw) {
            let start = search_from + rel;
            let end = start + kw.len();
            let left_ok = start == 0
                || bytes[start - 1].is_ascii_whitespace()
                || matches!(bytes[start - 1], b';' | b'&' | b'|' | b'(');
            let right_ok = end == bytes.len()
                || bytes[end].is_ascii_whitespace()
                || matches!(bytes[end], b';' | b'&' | b'|' | b')');
            if left_ok && right_ok {
                return true;
            }
            search_from = start + 1;
        }
    }
    false
}

fn substitution_end_body(source: &str, start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut index = start;
    while index < source.len() {
        let ch = source[index..].chars().next()?;
        if ch == '\\' && !in_single {
            index += 1;
            if index < source.len() {
                let next = source[index..].chars().next()?;
                index += next.len_utf8();
            }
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
                    return if has_untracked_substitution(body) {
                        None
                    } else {
                        Some(index)
                    };
                }
            }
        }
        index += ch.len_utf8();
    }
    None
}

fn arithmetic_end(source: &str, start: usize) -> Option<usize> {
    let mut depth = 2usize;
    let mut index = start;
    while index < source.len() {
        let ch = source[index..].chars().next()?;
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

fn parameter_end(raw: &str, start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut index = start;
    let mut quote: Option<char> = None;
    while index < raw.len() {
        let ch = raw[index..].chars().next()?;
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index < raw.len() {
                let next = raw[index..].chars().next()?;
                index += next.len_utf8();
            }
            continue;
        }
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
        } else if ch == '\'' && quote.is_none() {
            quote = Some('\'');
        } else if ch == '"' {
            quote = if quote == Some('"') { None } else { Some('"') };
        } else if raw[index..].starts_with("$(") && !raw[index..].starts_with("$((") {
            let end = substitution_end_body(raw, index + 2)?;
            index = end;
        } else if raw[index..].starts_with("${") {
            depth += 1;
            index += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
        index += ch.len_utf8();
    }
    None
}

// ── Value lattice ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ValueItem {
    Literal(String),
    Collapsed {
        text: String,
        names: BTreeSet<String>,
    },
    Dynamic,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BindingVal {
    Dynamic,
    Deferred,
    Overflow,
    Values(Vec<ValueItem>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ComparableVal {
    Dynamic,
    Deferred,
    Overflow,
    Set(BTreeSet<ValueItem>),
}

impl BindingVal {
    fn comparable(&self) -> ComparableVal {
        match self {
            BindingVal::Dynamic => ComparableVal::Dynamic,
            BindingVal::Deferred => ComparableVal::Deferred,
            BindingVal::Overflow => ComparableVal::Overflow,
            BindingVal::Values(v) => ComparableVal::Set(v.iter().cloned().collect()),
        }
    }

    fn is_empty_tuple(&self) -> bool {
        matches!(self, BindingVal::Values(v) if v.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandErr {
    Deferred,
    Unenumerable,
    Overflowed,
}

fn dedupe_values(items: impl IntoIterator<Item = ValueItem>) -> Vec<ValueItem> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn dedupe_strings(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn value_set(values: Vec<ValueItem>) -> BindingVal {
    if values.len() == 1 && values[0] == ValueItem::Dynamic {
        return BindingVal::Dynamic;
    }
    if values.len() > DELETE_BINDING_CAP {
        return BindingVal::Overflow;
    }
    BindingVal::Values(values)
}

fn value_tuple(val: &BindingVal) -> Result<Vec<ValueItem>, ExpandErr> {
    match val {
        BindingVal::Deferred => Err(ExpandErr::Deferred),
        BindingVal::Dynamic | BindingVal::Overflow => Ok(vec![ValueItem::Dynamic]),
        BindingVal::Values(v) => Ok(v.clone()),
    }
}

fn join_values(mine: &BindingVal, theirs: &BindingVal) -> BindingVal {
    if matches!(mine, BindingVal::Deferred) || matches!(theirs, BindingVal::Deferred) {
        return BindingVal::Deferred;
    }
    if matches!(mine, BindingVal::Overflow) || matches!(theirs, BindingVal::Overflow) {
        return BindingVal::Overflow;
    }
    let mut combined = Vec::new();
    match mine {
        BindingVal::Dynamic => combined.push(ValueItem::Dynamic),
        BindingVal::Values(v) => combined.extend(v.iter().cloned()),
        _ => {}
    }
    match theirs {
        BindingVal::Dynamic => combined.push(ValueItem::Dynamic),
        BindingVal::Values(v) => combined.extend(v.iter().cloned()),
        _ => {}
    }
    let merged = dedupe_values(combined);
    value_set(merged)
}

fn may_be_empty(value: &ValueItem) -> bool {
    matches!(value, ValueItem::Dynamic) || matches!(value, ValueItem::Literal(s) if s.is_empty())
}

fn has_glob(text: &str) -> bool {
    text.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

fn brief(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(40).collect()
}

fn field_value(text: &str, names: &BTreeSet<String>, glob: bool, trusted: bool) -> ValueItem {
    if trusted {
        return ValueItem::Trusted;
    }
    let mut full = text.to_owned();
    if glob {
        full.push_str(GLOB_MARK);
    }
    if names.is_empty() {
        return ValueItem::Literal(full);
    }
    if full.is_empty() {
        ValueItem::Dynamic
    } else {
        ValueItem::Collapsed {
            text: full,
            names: names.clone(),
        }
    }
}

fn split_value(value: &ValueItem) -> Option<(String, BTreeSet<String>, bool)> {
    let (raw, names) = match value {
        ValueItem::Literal(s) => (s.as_str(), BTreeSet::new()),
        ValueItem::Collapsed { text, names } => (text.as_str(), names.clone()),
        ValueItem::Dynamic | ValueItem::Trusted => return None,
    };
    if let Some(stripped) = raw.strip_suffix(GLOB_MARK) {
        Some((stripped.to_owned(), names, true))
    } else {
        Some((raw.to_owned(), names, false))
    }
}

fn text_of(value: &ValueItem) -> String {
    match value {
        ValueItem::Literal(s) => s.strip_suffix(GLOB_MARK).unwrap_or(s).to_owned(),
        ValueItem::Collapsed { text, .. } => {
            text.strip_suffix(GLOB_MARK).unwrap_or(text).to_owned()
        }
        ValueItem::Dynamic | ValueItem::Trusted => String::new(),
    }
}

// ── mktemp helper ───────────────────────────────────────────────────────

fn mkstemp_value(source: &str) -> Option<String> {
    let trimmed = source.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("mktemp") {
        rest
    } else {
        trimmed.strip_prefix("command mktemp")?
    };
    let words: Vec<String> = shell_words(body, true, true)
        .ok()?
        .into_iter()
        .map(|w| w.text)
        .collect();
    let mut tmpdir: Option<String> = None;
    let mut index = 0usize;
    while index < words.len() {
        let word = words[index].as_str();
        if matches!(
            word,
            "-d" | "-u" | "-t" | "-q" | "--directory" | "--dry-run" | "--quiet" | "--suffix"
        ) {
            index += 1;
            continue;
        }
        if matches!(word, "-p" | "--tmpdir") {
            if index + 1 >= words.len() {
                return None;
            }
            tmpdir = Some(words[index + 1].clone());
            index += 2;
            continue;
        }
        if let Some(val) = word.strip_prefix("--tmpdir=") {
            tmpdir = Some(val.to_owned());
            index += 1;
            continue;
        }
        if word.starts_with('-') {
            return None;
        }
        index += 1;
    }
    if let Some(ref td) = tmpdir {
        if !td.is_empty() && (!td.contains('/') || !td.starts_with('/')) {
            return None;
        }
    }
    let base = match tmpdir.as_deref() {
        Some(td) if !td.is_empty() => td.trim_end_matches('/'),
        _ => "/tmp",
    };
    Some(posix_join(base, ".tofu-delete-guard-mktemp"))
}

// ── Word expansion ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Field {
    text: String,
    names: BTreeSet<String>,
    glob: bool,
    trusted: bool,
}

#[derive(Debug, Clone)]
struct Alternative {
    closed: Vec<Field>,
    text: String,
    names: BTreeSet<String>,
    glob: bool,
    present: bool,
    uncertain: BTreeSet<String>,
    trusted: bool,
}

impl Alternative {
    fn start() -> Self {
        Self {
            closed: Vec::new(),
            text: String::new(),
            names: BTreeSet::new(),
            glob: false,
            present: false,
            uncertain: BTreeSet::new(),
            trusted: false,
        }
    }
}

struct Expansion {
    candidates: Vec<String>,
    unproven: BTreeSet<String>,
    collapsed: Vec<BTreeSet<String>>,
}

enum WordResult {
    Single(WordExpansion),
    Braced(Vec<(Vec<Field>, BTreeSet<String>)>),
}

impl WordResult {
    fn fields(self) -> Vec<(Vec<Field>, BTreeSet<String>)> {
        match self {
            WordResult::Single(we) => we.fields(),
            WordResult::Braced(alts) => alts,
        }
    }

    fn values(self) -> Vec<ValueItem> {
        match self {
            WordResult::Single(we) => we.values(),
            WordResult::Braced(_) => vec![ValueItem::Dynamic],
        }
    }
}

fn brace_variants(raw: &str) -> Result<Option<Vec<String>>, ExpandErr> {
    let Some((start, end, parts)) = first_brace(raw)? else {
        return Ok(None);
    };
    let mut variants = Vec::new();
    for part in parts {
        let word = format!("{}{}{}", &raw[..start], part, &raw[end + 1..]);
        match brace_variants(&word)? {
            Some(sub) => variants.extend(sub),
            None => variants.push(word),
        }
        if variants.len() > DELETE_BINDING_CAP {
            return Err(ExpandErr::Overflowed);
        }
    }
    Ok(Some(variants))
}

fn first_brace(raw: &str) -> Result<Option<(usize, usize, Vec<String>)>, ExpandErr> {
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < raw.len() {
        let ch = raw[index..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index < raw.len() {
                let next = raw[index..].chars().next().expect("char");
                index += next.len_utf8();
            }
            continue;
        }
        if ch == '\'' && quote != Some('"') {
            quote = if quote == Some('\'') {
                None
            } else {
                Some('\'')
            };
        } else if ch == '"' && quote != Some('\'') {
            quote = if quote == Some('"') { None } else { Some('"') };
        } else if ch == '{' && quote.is_none() && !(index > 0 && raw.as_bytes()[index - 1] == b'$')
        {
            if let Some((end, parts)) = brace_parts(raw, index)? {
                return Ok(Some((index, end, parts)));
            }
        }
        index += ch.len_utf8();
    }
    Ok(None)
}

fn brace_parts(raw: &str, start: usize) -> Result<Option<(usize, Vec<String>)>, ExpandErr> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut index = start;
    let mut cut = vec![start];
    let mut closed = false;
    while index < raw.len() {
        let ch = raw[index..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            index += 1;
            if index < raw.len() {
                let next = raw[index..].chars().next().expect("char");
                index += next.len_utf8();
            }
            continue;
        }
        if ch == '\'' && quote != Some('"') {
            quote = if quote == Some('\'') {
                None
            } else {
                Some('\'')
            };
        } else if ch == '"' && quote != Some('\'') {
            quote = if quote == Some('"') { None } else { Some('"') };
        } else if quote.is_none() && ch == '{' && !(index > 0 && raw.as_bytes()[index - 1] == b'$')
        {
            depth += 1;
        } else if quote.is_none() && ch == '}' {
            depth -= 1;
            if depth == 0 {
                cut.push(index);
                closed = true;
                break;
            }
        } else if quote.is_none() && ch == ',' && depth == 1 {
            cut.push(index);
        }
        index += ch.len_utf8();
    }
    if !closed {
        return Ok(None);
    }
    let end = *cut.last().expect("cut");
    if cut.len() > 2 {
        let parts = cut
            .windows(2)
            .map(|w| raw[w[0] + 1..w[1]].to_owned())
            .collect();
        return Ok(Some((end, parts)));
    }
    let inner = &raw[start + 1..end];
    let Some(caps) = brace_sequence_re().captures(inner) else {
        return Ok(None);
    };
    let numbers = caps.get(1).is_some();
    let (first, last): (i64, i64) = if numbers {
        let a = caps
            .get(1)
            .expect("g1")
            .as_str()
            .parse::<i64>()
            .map_err(|_| ExpandErr::Unenumerable)?;
        let b = caps
            .get(2)
            .expect("g2")
            .as_str()
            .parse::<i64>()
            .map_err(|_| ExpandErr::Unenumerable)?;
        (a, b)
    } else {
        let a = caps.get(4).expect("g4").as_str().chars().next().expect("c") as i64;
        let b = caps.get(5).expect("g5").as_str().chars().next().expect("c") as i64;
        (a, b)
    };
    let raw_step: i64 = caps
        .get(3)
        .or_else(|| caps.get(6))
        .map(|m| m.as_str().parse::<i64>().unwrap_or(1))
        .unwrap_or(1);
    let step = raw_step.unsigned_abs().max(1);
    let span = last.abs_diff(first);
    let count = (span / step) + 1;
    if count > DELETE_BINDING_CAP as u64 {
        return Err(ExpandErr::Overflowed);
    }
    let step_i64 = step as i64;
    let direction = if last >= first { step_i64 } else { -step_i64 };
    let mut parts = Vec::with_capacity(count as usize);
    for pos in 0..(count as i64) {
        let val = first + pos * direction;
        if numbers {
            parts.push(val.to_string());
        } else {
            parts.push(char::from_u32(val as u32).unwrap_or('a').to_string());
        }
    }
    Ok(Some((end, parts)))
}

fn expand_word(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    split: bool,
    heredoc: bool,
) -> Result<WordResult, ExpandErr> {
    if split && !heredoc {
        if let Some(variants) = brace_variants(raw)? {
            let mut fields = scan_word(raw, state, home, split, heredoc)?.fields();
            let mut products: Vec<(Vec<Field>, BTreeSet<String>)> =
                vec![(Vec::new(), BTreeSet::new())];
            for variant in variants {
                let alts = scan_word(&variant, state, home, split, heredoc)?.fields();
                let mut next = Vec::new();
                for (fields_so_far, uncertain) in &products {
                    for (more, more_uncertain) in &alts {
                        let mut f = fields_so_far.clone();
                        f.extend(more.iter().cloned());
                        let mut u = uncertain.clone();
                        u.extend(more_uncertain.iter().cloned());
                        next.push((f, u));
                        if next.len() > DELETE_BINDING_CAP {
                            return Err(ExpandErr::Overflowed);
                        }
                    }
                }
                products = next;
            }
            fields.extend(products);
            return Ok(WordResult::Braced(fields));
        }
    }
    Ok(WordResult::Single(scan_word(
        raw, state, home, split, heredoc,
    )?))
}

fn expand_delete_operand(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
) -> Result<Option<Expansion>, ExpandErr> {
    let mut words = vec![raw.to_owned()];
    match brace_variants(raw) {
        Ok(Some(v)) => words.extend(v),
        Ok(None) => {}
        Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
    }
    let mut alternatives = Vec::new();
    for word in &words {
        match scan_word(word, state, home, true, false) {
            Ok(we) => alternatives.extend(we.fields()),
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        }
    }
    let mut candidates = Vec::new();
    let mut collapsed = Vec::new();
    let mut unproven = BTreeSet::new();
    for (fields, _uncertain) in alternatives {
        for field in fields {
            if field.trusted {
                continue;
            }
            let mut cand = field.text;
            if field.glob {
                cand.push_str(GLOB_MARK);
            }
            unproven.extend(field.names.iter().cloned());
            collapsed.push(field.names);
            candidates.push(cand);
        }
    }
    Ok(Some(Expansion {
        candidates,
        unproven,
        collapsed,
    }))
}

fn scan_word(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    split: bool,
    heredoc: bool,
) -> Result<WordExpansion, ExpandErr> {
    let mut expansion = WordExpansion::new(split);
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let len = raw.len();
    while index < len {
        let ch = raw[index..].chars().next().expect("char");
        if quote == Some('\'') {
            let Some(rel) = raw[index..].find('\'') else {
                return Err(ExpandErr::Unenumerable);
            };
            expansion.literal(&raw[index..index + rel], true);
            quote = None;
            index = index + rel + 1;
        } else if ch == '\\' {
            index = expansion.escape(raw, index, quote == Some('"'), heredoc);
        } else if ch == '\'' && quote.is_none() && !heredoc {
            expansion.quote_seen();
            quote = Some('\'');
            index += 1;
        } else if ch == '"' && !heredoc {
            if quote.is_none()
                && !raw[index..].starts_with("\"$@\"")
                && !raw[index..].starts_with("\"${@}\"")
            {
                expansion.quote_seen();
            }
            quote = if quote.is_some() { None } else { Some('"') };
            index += 1;
        } else if ch == '$' {
            index = expansion.dollar(raw, index, quote == Some('"') || heredoc, state, home)?;
        } else if ch == '`' {
            index = expansion.backtick(raw, index, quote == Some('"') || heredoc, state, home)?;
        } else if ch == '~' && index == 0 && quote.is_none() && !heredoc {
            index = expansion.tilde(raw, state, home)?;
        } else {
            let mut end = index + ch.len_utf8();
            while end < len {
                let c2 = raw[end..].chars().next().expect("char");
                if matches!(c2, '\\' | '\'' | '"' | '$' | '`') {
                    break;
                }
                end += c2.len_utf8();
            }
            expansion.literal(&raw[index..end], quote.is_some() || heredoc);
            index = end;
        }
    }
    if quote.is_some() {
        return Err(ExpandErr::Unenumerable);
    }
    Ok(expansion)
}

struct WordExpansion {
    split: bool,
    alternatives: Vec<Alternative>,
}

impl WordExpansion {
    fn new(split: bool) -> Self {
        Self {
            split,
            alternatives: vec![Alternative::start()],
        }
    }

    fn fields(self) -> Vec<(Vec<Field>, BTreeSet<String>)> {
        self.alternatives
            .into_iter()
            .map(|alt| {
                let closed = close_field(alt);
                (closed.closed, closed.uncertain)
            })
            .collect()
    }

    fn values(self) -> Vec<ValueItem> {
        dedupe_values(
            self.alternatives
                .into_iter()
                .map(|alt| field_value(&alt.text, &alt.names, alt.glob, alt.trusted)),
        )
    }

    fn literal(&mut self, chunk: &str, quoted: bool) {
        let glob = self.split && !quoted && has_glob(chunk);
        for alt in &mut self.alternatives {
            alt.text.push_str(chunk);
            alt.glob = alt.glob || glob;
            alt.present = alt.present || quoted || !chunk.is_empty();
        }
    }

    fn quote_seen(&mut self) {
        for alt in &mut self.alternatives {
            alt.present = true;
        }
    }

    fn keep(&mut self, alts: Vec<Alternative>) -> Result<(), ExpandErr> {
        if alts.len() > DELETE_BINDING_CAP {
            return Err(ExpandErr::Overflowed);
        }
        self.alternatives = alts;
        Ok(())
    }

    fn ifs(&self, state: &DeleteGuardState) -> Result<String, ExpandErr> {
        match state.bindings.get("IFS") {
            None => Ok(DEFAULT_IFS.to_owned()),
            Some(BindingVal::Values(v)) if v.len() == 1 => match &v[0] {
                ValueItem::Literal(s) => Ok(s.clone()),
                _ => Err(ExpandErr::Unenumerable),
            },
            _ => Err(ExpandErr::Unenumerable),
        }
    }

    fn splice(
        &mut self,
        values: &[ValueItem],
        name: Option<&str>,
        quoted: bool,
        state: &DeleteGuardState,
    ) -> Result<(), ExpandErr> {
        let unquoted = self.split && !quoted;
        let ifs = if unquoted {
            self.ifs(state)?
        } else {
            String::new()
        };
        let mut next = Vec::new();
        for alt in &self.alternatives {
            for val in values {
                next.push(splice_alt(alt, val, name, quoted, unquoted, &ifs));
            }
        }
        self.keep(next)
    }

    fn escape(&mut self, raw: &str, index: usize, in_double: bool, heredoc: bool) -> usize {
        let rest = &raw[index + 1..];
        if let Some(following) = rest.chars().next() {
            let special = !(in_double || heredoc)
                || matches!(following, '$' | '`' | '\\' | '\n')
                || (in_double && following == '"');
            if special {
                if following != '\n' {
                    let mut buf = [0u8; 4];
                    self.literal(following.encode_utf8(&mut buf), true);
                }
                return index + 1 + following.len_utf8();
            }
        }
        self.literal("\\", true);
        index + 1
    }

    fn dollar(
        &mut self,
        raw: &str,
        index: usize,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let rest = &raw[index + 1..];
        let following = rest.chars().next();
        if following == Some('\'') && !quoted {
            return self.ansi_c(raw, index, state);
        }
        if following == Some('"') && !quoted {
            return Ok(index + 1);
        }
        if raw[index..].starts_with("$((") {
            if let Some(end) = arithmetic_end(raw, index + 3) {
                self.literal("0", true);
                return Ok(end);
            }
        }
        if following == Some('(') {
            let Some(end) = substitution_end_body(raw, index + 2) else {
                return Err(ExpandErr::Unenumerable);
            };
            let body = raw[index + 2..end].trim();
            let vals = substitution_values(body, state, home)?;
            let label = format!("$({})", brief(body));
            self.splice(&vals, Some(&label), quoted, state)?;
            return Ok(end + 1);
        }
        if following == Some('{') {
            let Some(end) = parameter_end(raw, index + 2) else {
                return Err(ExpandErr::Unenumerable);
            };
            self.parameter(&raw[index + 2..end], quoted, state, home)?;
            return Ok(end + 1);
        }
        if let Some(m) = parameter_name_re().find(rest) {
            let matched = m.as_str();
            let first = matched.chars().next().expect("first");
            let name = if first.is_ascii_digit() {
                &matched[..1]
            } else {
                matched
            };
            self.parameter(name, quoted, state, home)?;
            return Ok(index + 1 + name.len());
        }
        self.literal("$", true);
        Ok(index + 1)
    }

    fn backtick(
        &mut self,
        raw: &str,
        index: usize,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let mut body = String::new();
        let mut pos = index + 1;
        while pos < raw.len() {
            let ch = raw[pos..].chars().next().expect("char");
            if ch == '`' {
                let text = body.trim();
                let vals = substitution_values(text, state, home)?;
                let label = format!("`{}`", brief(text));
                self.splice(&vals, Some(&label), quoted, state)?;
                return Ok(pos + 1);
            }
            if ch == '\\' {
                if let Some(next) = raw[pos + 1..].chars().next() {
                    if matches!(next, '$' | '`' | '\\') {
                        body.push(next);
                        pos += 1 + next.len_utf8();
                        continue;
                    }
                }
            }
            body.push(ch);
            pos += ch.len_utf8();
        }
        Err(ExpandErr::Unenumerable)
    }

    fn tilde(
        &mut self,
        raw: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<usize, ExpandErr> {
        let tail = match raw.find('/') {
            Some(slash) => &raw[1..slash],
            None => &raw[1..],
        };
        if !tail.is_empty() {
            return Err(ExpandErr::Unenumerable);
        }
        let vals = self.parameter_values("HOME", state, home)?;
        self.splice(&vals, Some("HOME"), true, state)?;
        Ok(1)
    }

    fn ansi_c(
        &mut self,
        raw: &str,
        index: usize,
        state: &DeleteGuardState,
    ) -> Result<usize, ExpandErr> {
        let mut decoded = String::new();
        let Some(end) = ansi_c_span(raw, index, &mut decoded) else {
            return Err(ExpandErr::Unenumerable);
        };
        let posix_fallback = format!("${}", &raw[index + 2..end - 1]);
        self.splice(
            &[
                ValueItem::Literal(decoded),
                ValueItem::Literal(posix_fallback),
            ],
            None,
            true,
            state,
        )?;
        Ok(end)
    }

    fn parameter(
        &mut self,
        inner: &str,
        quoted: bool,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<(), ExpandErr> {
        if matches!(inner, "@" | "*") {
            return self.arguments(inner == "*" && quoted, quoted, state);
        }
        if matches!(inner, "#" | "?" | "$") || (inner.starts_with('#') && inner.len() > 1) {
            self.literal("0", true);
            return Ok(());
        }
        if inner == "-" {
            self.literal("h", true);
            return Ok(());
        }
        if inner == "0" {
            let vals = value_tuple(&state.zero)?;
            return self.splice(&vals, Some("$0"), quoted, state);
        }
        if inner.starts_with('!') {
            let label = format!("${inner}");
            return self.splice(&[ValueItem::Dynamic], Some(&label), quoted, state);
        }
        let Some(m) = parameter_name_re().find(inner) else {
            return Err(ExpandErr::Unenumerable);
        };
        let name = m.as_str();
        let rest = &inner[m.end()..];
        if rest.starts_with('[') {
            return self.splice(&[ValueItem::Dynamic], Some(name), quoted, state);
        }
        if matches!(name, "@" | "*") {
            if !rest.starts_with(':')
                || rest.starts_with(":-")
                || rest.starts_with(":=")
                || rest.starts_with(":?")
                || rest.starts_with(":+")
            {
                return Err(ExpandErr::Unenumerable);
            }
            return self.arguments(name == "*" && quoted, quoted, state);
        }
        let mut values = self.parameter_values(name, state, home)?;
        if !rest.is_empty() {
            let Some(&op) = PARAMETER_OPERATORS.iter().find(|&&op| rest.starts_with(op)) else {
                return Err(ExpandErr::Unenumerable);
            };
            values = self.operate(&values, op, &rest[op.len()..], state, home)?;
        }
        self.splice(&values, Some(name), quoted, state)
    }

    fn parameter_values(
        &self,
        name: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
            let num = name.parse::<usize>().unwrap_or(0);
            let bv = state.positional_value(num);
            return value_tuple(&bv);
        }
        if matches!(name, "@" | "*") {
            return Ok(vec![ValueItem::Dynamic]);
        }
        if matches!(name, "#" | "?" | "$") {
            return Ok(vec![ValueItem::Literal("0".into())]);
        }
        if name == "PWD" && !state.bindings.contains_key("PWD") {
            let Some(cwds) = state.cwd_values()? else {
                return Err(ExpandErr::Unenumerable);
            };
            return Ok(cwds.into_iter().map(ValueItem::Literal).collect());
        }
        if name == "HOME"
            && !state.bindings.contains_key("HOME")
            && state
                .environment
                .as_ref()
                .and_then(|e| e.get("HOME"))
                .is_none_or(String::is_empty)
        {
            return Ok(if !home.is_empty() {
                vec![ValueItem::Literal(home.to_owned())]
            } else {
                vec![ValueItem::Dynamic]
            });
        }
        let value = state.get_value(name)?;
        if matches!(value, BindingVal::Overflow) && !self.split {
            return Err(ExpandErr::Overflowed);
        }
        value_tuple(&value)
    }

    fn word_values(
        &self,
        word: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        Ok(expand_word(word, state, home, false, false)?.values())
    }

    fn operate(
        &self,
        values: &[ValueItem],
        operator: &str,
        word: &str,
        state: &DeleteGuardState,
        home: &str,
    ) -> Result<Vec<ValueItem>, ExpandErr> {
        let colon = operator.starts_with(':');
        if matches!(operator, ":-" | "-" | ":=" | "=") {
            let default = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Literal(s) if s.is_empty() => {
                        out.extend(default.iter().cloned());
                        if !colon {
                            out.push(ValueItem::Literal(String::new()));
                        }
                    }
                    ValueItem::Dynamic => {
                        out.extend(default.iter().cloned());
                        out.push(if colon {
                            ValueItem::Trusted
                        } else {
                            ValueItem::Dynamic
                        });
                    }
                    _ => out.push(value.clone()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, ":?" | "?") {
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Literal(s) if s.is_empty() && colon => {}
                    ValueItem::Dynamic => out.push(if colon {
                        ValueItem::Trusted
                    } else {
                        ValueItem::Dynamic
                    }),
                    _ => out.push(value.clone()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, ":+" | "+") {
            let alternate = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                match value {
                    ValueItem::Dynamic => {
                        out.push(ValueItem::Literal(String::new()));
                        out.extend(alternate.iter().cloned());
                    }
                    ValueItem::Literal(s) if s.is_empty() && !colon => {
                        out.push(ValueItem::Literal(String::new()));
                        out.extend(alternate.iter().cloned());
                    }
                    ValueItem::Literal(s) if s.is_empty() => {
                        out.push(ValueItem::Literal(String::new()));
                    }
                    _ => out.extend(alternate.iter().cloned()),
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, "#" | "##" | "%" | "%%") {
            let patterns = self.word_values(word, state, home)?;
            let mut out = Vec::new();
            for value in values {
                for pat in &patterns {
                    out.push(trim_value(value, pat, operator));
                }
            }
            return Ok(dedupe_values(out));
        }
        if matches!(operator, "/" | "//" | "/#" | "/%") {
            let (pattern, replacement) = match word.split_once('/') {
                Some((p, r)) => (p, r),
                None => (word, ""),
            };
            let patterns = self.word_values(pattern, state, home)?;
            let replacements = self.word_values(replacement, state, home)?;
            let mut out = Vec::new();
            for value in values {
                for pat in &patterns {
                    for rep in &replacements {
                        out.push(replace_pattern(value, operator, pat, rep));
                    }
                }
            }
            return Ok(dedupe_values(out));
        }
        if operator == ":" {
            return Ok(dedupe_values(
                values.iter().map(|v| substring_value(v, word)),
            ));
        }
        if matches!(operator, "^" | "^^" | "," | ",,") && word.is_empty() {
            return Ok(dedupe_values(
                values.iter().map(|v| convert_case(v, operator)),
            ));
        }
        Ok(vec![ValueItem::Dynamic])
    }

    fn arguments(
        &mut self,
        joined: bool,
        quoted: bool,
        state: &DeleteGuardState,
    ) -> Result<(), ExpandErr> {
        let (prefix, tail) = &state.positional;
        if joined {
            for (pos, value) in prefix.iter().enumerate() {
                if pos > 0 {
                    self.literal(" ", true);
                }
                let vals = value_tuple(value)?;
                let label = format!("${}", pos + 1);
                self.splice(&vals, Some(&label), true, state)?;
            }
            if !tail.is_empty_tuple() {
                let without = self.alternatives.clone();
                if !prefix.is_empty() {
                    self.literal(" ", true);
                }
                let vals = value_tuple(tail)?;
                self.splice(&vals, Some("$*"), true, state)?;
                let mut combined = without;
                combined.append(&mut self.alternatives);
                self.keep(combined)?;
            }
            return Ok(());
        }
        let unquoted = self.split && !quoted;
        let ifs = if unquoted {
            self.ifs(state)?
        } else {
            String::new()
        };
        let mut alts = std::mem::take(&mut self.alternatives);
        for (pos, value) in prefix.iter().enumerate() {
            if pos > 0 {
                alts = alts.into_iter().map(close_field).collect();
            }
            let vals = value_tuple(value)?;
            let label = format!("${}", pos + 1);
            let mut next = Vec::new();
            for alt in &alts {
                for item in &vals {
                    next.push(splice_alt(alt, item, Some(&label), quoted, unquoted, &ifs));
                }
            }
            if next.len() > DELETE_BINDING_CAP {
                return Err(ExpandErr::Overflowed);
            }
            alts = next;
        }
        if !tail.is_empty_tuple() {
            let vals = value_tuple(tail)?;
            let mut more = Vec::new();
            for alt in &alts {
                let base = if !prefix.is_empty() {
                    close_field(alt.clone())
                } else {
                    alt.clone()
                };
                for item in &vals {
                    more.push(splice_alt(&base, item, Some("$@"), quoted, unquoted, &ifs));
                }
            }
            alts.extend(more);
            for alt in &mut alts {
                alt.uncertain.insert("$@".into());
            }
        }
        self.keep(alts)
    }
}

fn split_by_ifs<'a>(text: &'a str, ifs: &str) -> Vec<&'a str> {
    if ifs.is_empty() || text.is_empty() {
        return vec![text];
    }
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("char");
        if ifs.contains(ch) {
            parts.push(&text[seg_start..i]);
            i += ch.len_utf8();
            while i < text.len() {
                let c2 = text[i..].chars().next().expect("char");
                if ifs.contains(c2) {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
            seg_start = i;
        } else {
            i += ch.len_utf8();
        }
    }
    parts.push(&text[seg_start..]);
    parts
}

fn splice_alt(
    alternative: &Alternative,
    value: &ValueItem,
    name: Option<&str>,
    quoted: bool,
    unquoted: bool,
    ifs: &str,
) -> Alternative {
    let mut alt = alternative.clone();
    match value {
        ValueItem::Dynamic | ValueItem::Trusted => {
            let label = name.unwrap_or("an expansion").to_owned();
            let is_dynamic = matches!(value, ValueItem::Dynamic);
            let is_trusted = matches!(value, ValueItem::Trusted);
            if is_dynamic {
                alt.names.insert(label.clone());
            }
            alt.present = alt.present || quoted || is_trusted;
            alt.trusted = alt.trusted || is_trusted;
            if unquoted {
                alt.uncertain.insert(label);
            }
            return alt;
        }
        ValueItem::Literal(_) | ValueItem::Collapsed { .. } => {}
    }
    let (raw_text, names) = match value {
        ValueItem::Collapsed { text, names } => (text.as_str(), names.clone()),
        ValueItem::Literal(s) => (s.as_str(), BTreeSet::new()),
        _ => unreachable!(),
    };
    let (text, marked) = match raw_text.strip_suffix(GLOB_MARK) {
        Some(stripped) => (stripped, true),
        None => (raw_text, false),
    };
    let segments = split_by_ifs(text, ifs);
    let last_pos = segments.len() - 1;
    for (pos, seg) in segments.into_iter().enumerate() {
        if pos > 0 {
            alt = close_field(alt);
        }
        alt.text.push_str(seg);
        alt.names.extend(names.iter().cloned());
        alt.glob = alt.glob || (unquoted && has_glob(seg)) || (marked && pos == last_pos);
        alt.present = alt.present || quoted || !seg.is_empty();
    }
    if !ifs.is_empty()
        && ifs
            .chars()
            .any(|ch| !DEFAULT_IFS.contains(ch) && text.contains(ch))
    {
        alt.uncertain.insert("IFS".into());
    }
    alt
}

fn close_field(mut alt: Alternative) -> Alternative {
    if alt.present || !alt.text.is_empty() {
        alt.closed.push(Field {
            text: std::mem::take(&mut alt.text),
            names: std::mem::take(&mut alt.names),
            glob: alt.glob,
            trusted: alt.trusted,
        });
    } else {
        alt.text.clear();
        alt.names.clear();
    }
    alt.glob = false;
    alt.present = false;
    alt.trusted = false;
    alt
}

fn trim_value(value: &ValueItem, pattern: &ValueItem, operator: &str) -> ValueItem {
    let ValueItem::Literal(pat) = pattern else {
        return ValueItem::Dynamic;
    };
    let Some((text, names, glob)) = split_value(value) else {
        return ValueItem::Dynamic;
    };
    if glob {
        return ValueItem::Dynamic;
    }
    let bounds: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let trimmed = if matches!(operator, "#" | "##") {
        let cut = if operator == "#" {
            bounds
                .iter()
                .copied()
                .find(|&end| fnmatchcase(&text[..end], pat))
                .unwrap_or(0)
        } else {
            bounds
                .iter()
                .rev()
                .copied()
                .find(|&end| fnmatchcase(&text[..end], pat))
                .unwrap_or(0)
        };
        &text[cut..]
    } else {
        let cut = if operator == "%" {
            bounds
                .iter()
                .rev()
                .copied()
                .find(|&start| fnmatchcase(&text[start..], pat))
                .unwrap_or(text.len())
        } else {
            bounds
                .iter()
                .copied()
                .find(|&start| fnmatchcase(&text[start..], pat))
                .unwrap_or(text.len())
        };
        &text[..cut]
    };
    field_value(trimmed, &names, false, false)
}

fn replace_pattern(
    value: &ValueItem,
    operator: &str,
    pattern: &ValueItem,
    replacement: &ValueItem,
) -> ValueItem {
    let (ValueItem::Literal(val), ValueItem::Literal(pat), ValueItem::Literal(rep)) =
        (value, pattern, replacement)
    else {
        return ValueItem::Dynamic;
    };
    if has_glob(pat) || val.ends_with(GLOB_MARK) {
        return ValueItem::Dynamic;
    }
    if pat.is_empty() {
        return ValueItem::Literal(val.clone());
    }
    let out = match operator {
        "/" => val.replacen(pat.as_str(), rep.as_str(), 1),
        "//" => val.replace(pat.as_str(), rep.as_str()),
        "/#" => match val.strip_prefix(pat.as_str()) {
            Some(rest) => format!("{rep}{rest}"),
            None => val.clone(),
        },
        _ => match val.strip_suffix(pat.as_str()) {
            Some(rest) => format!("{rest}{rep}"),
            None => val.clone(),
        },
    };
    ValueItem::Literal(out)
}

fn substring_value(value: &ValueItem, specification: &str) -> ValueItem {
    let ValueItem::Literal(val) = value else {
        return ValueItem::Dynamic;
    };
    if val.ends_with(GLOB_MARK) {
        return ValueItem::Dynamic;
    }
    let parts: Vec<&str> = specification.split(':').collect();
    if parts.len() != 1 && parts.len() != 2 {
        return ValueItem::Dynamic;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in parts {
        let Ok(n) = part.trim().parse::<isize>() else {
            return ValueItem::Dynamic;
        };
        numbers.push(n);
    }
    let chars: Vec<char> = val.chars().collect();
    let len = chars.len() as isize;
    let start = if numbers[0] >= 0 {
        numbers[0].min(len) as usize
    } else {
        (len + numbers[0]).max(0) as usize
    };
    if numbers.len() == 1 {
        return ValueItem::Literal(chars[start..].iter().collect());
    }
    let end_isize = if numbers[1] >= 0 {
        (start as isize) + numbers[1]
    } else {
        len + numbers[1]
    };
    let end = end_isize.clamp(0, len) as usize;
    if end <= start {
        ValueItem::Literal(String::new())
    } else {
        ValueItem::Literal(chars[start..end].iter().collect())
    }
}

fn convert_case(value: &ValueItem, operator: &str) -> ValueItem {
    let Some((mut text, names, glob)) = split_value(value) else {
        return value.clone();
    };
    match operator {
        "^^" => text = text.to_uppercase(),
        ",," => text = text.to_lowercase(),
        "^" | "," if !text.is_empty() => {
            let mut chars = text.chars();
            if let Some(first) = chars.next() {
                let converted: String = if operator == "^" {
                    first.to_uppercase().collect()
                } else {
                    first.to_lowercase().collect()
                };
                text = format!("{converted}{}", chars.as_str());
            }
        }
        _ => {}
    }
    field_value(&text, &names, glob, false)
}

// ── Command substitution producers ──────────────────────────────────────

fn redirects_output(item: &ShellItem) -> bool {
    for (operator, _) in item.redirects() {
        if let Some(caps) = output_redirect_re().captures(operator) {
            if caps.get(1).is_none_or(|m| m.as_str() == "1") {
                return true;
            }
        }
    }
    false
}

fn substitution_values(
    body: &str,
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if let Some(mk) = mkstemp_value(body) {
        return Ok(vec![ValueItem::Literal(mk)]);
    }
    let Ok(items) = parse_shell_structure(body) else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    if items.is_empty()
        || !items.iter().all(|item| {
            matches!(item, ShellItem::SimpleCommand { .. })
                && item.heredocs().is_empty()
                && !redirects_output(item)
        })
    {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ShellItem::SimpleCommand {
        words: first_words, ..
    } = &items[0]
    else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    let first_lit: Vec<String> = first_words
        .iter()
        .map(|w| literal_command_word(w))
        .collect();
    if items.len() == 2 && first_lit.first().map(String::as_str) == Some("cd") {
        if let ShellItem::SimpleCommand {
            words: second_words,
            separator: second_sep,
            ..
        } = &items[1]
        {
            if matches!(second_sep.as_str(), "&&" | ";" | "\n") {
                let second_lit: Vec<String> = second_words
                    .iter()
                    .map(|w| literal_command_word(w))
                    .collect();
                let second_refs: Vec<&str> = second_lit.iter().map(String::as_str).collect();
                if matches!(
                    second_refs.as_slice(),
                    ["pwd"] | ["pwd", "-L"] | ["pwd", "-P"]
                ) {
                    return directory_output(state, first_words, home, second_sep == "&&");
                }
            }
        }
    }
    if items.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ProgramViews::Known(views) = program_views(first_words, 0) else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    if views.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let (literal, raw) = &views[0];
    producer_output(posix_basename(&literal[0]), literal, raw, state, home)
}

fn is_producer(head: &str) -> bool {
    matches!(
        head,
        "pwd" | "echo" | "printf" | "dirname" | "basename" | "git"
    )
}

fn producer_output(
    head: &str,
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    match head {
        "pwd" => pwd_output(state),
        "echo" => echo_output(raw, state, home),
        "printf" => printf_output(raw, state, home),
        "dirname" => dirname_output(raw, state, home),
        "basename" => basename_output(literal, raw, state, home),
        "git" => git_output(literal, raw, state, home),
        _ => Ok(vec![ValueItem::Dynamic]),
    }
}

fn pwd_output(state: &DeleteGuardState) -> Result<Vec<ValueItem>, ExpandErr> {
    let Some(cwds) = state.cwd_values()? else {
        return Err(ExpandErr::Unenumerable);
    };
    Ok(cwds.into_iter().map(ValueItem::Literal).collect())
}

fn echo_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut operands: Vec<String> = raw[1..].to_vec();
    while let Some(first) = operands.first() {
        let lit = literal_command_word(first);
        if echo_flag_re().is_match(&lit) {
            operands.remove(0);
            if lit[1..].chars().any(|c| c != 'n') {
                return Ok(vec![ValueItem::Dynamic]);
            }
        } else {
            break;
        }
    }
    let output = joined_output(&operands, state, home, " ")?;
    if output.iter().any(|v| text_of(v).contains('\\')) {
        Ok(vec![ValueItem::Dynamic])
    } else {
        Ok(output)
    }
}

fn printf_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() < 2 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let formats = expand_word(&raw[1], state, home, false, false)?.values();
    if formats.len() != 1 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let ValueItem::Literal(fmt_str) = &formats[0] else {
        return Ok(vec![ValueItem::Dynamic]);
    };
    let form = fmt_str.strip_suffix("\\n").unwrap_or(fmt_str);
    if form == "%s" {
        let output = joined_output(&raw[2..], state, home, "")?;
        if output.iter().any(|v| text_of(v).contains('\n')) {
            return Ok(vec![ValueItem::Dynamic]);
        }
        return Ok(output);
    }
    if !form.contains('%') && !form.contains('\\') && raw.len() == 2 {
        return Ok(vec![ValueItem::Literal(form.to_owned())]);
    }
    Ok(vec![ValueItem::Dynamic])
}

fn makes_no_field(raw: &str, state: &DeleteGuardState, home: &str) -> Result<bool, ExpandErr> {
    let alts = expand_word(raw, state, home, true, false)?.fields();
    Ok(alts
        .iter()
        .all(|(fields, uncertain)| fields.is_empty() && uncertain.is_empty()))
}

fn dirname_output(
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() != 2 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    if makes_no_field(&raw[1], state, home)? {
        return Ok(vec![ValueItem::Literal(String::new())]);
    }
    mapped_output(
        &raw[1],
        state,
        home,
        posix_dirname_shell,
        ValueItem::Trusted,
    )
}

fn basename_output(
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    if raw.len() != 2 && raw.len() != 3 {
        return Ok(vec![ValueItem::Dynamic]);
    }
    if raw.len() == 2 && makes_no_field(&raw[1], state, home)? {
        return Ok(vec![ValueItem::Literal(String::new())]);
    }
    let suffix = if raw.len() == 3 {
        literal[2].as_str()
    } else {
        ""
    };
    mapped_output(
        &raw[1],
        state,
        home,
        |p| posix_basename_shell(p, suffix),
        ValueItem::Dynamic,
    )
}

fn git_output(
    literal: &[String],
    raw: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut operands: &[String] = &literal[1..];
    let mut bases: Option<Vec<String>> = None;
    if operands.first().map(String::as_str) == Some("-C") && operands.len() > 1 {
        let (dests, stays) = cd_destinations(state, &raw[2..3], home)?;
        if stays {
            return Ok(vec![ValueItem::Dynamic]);
        }
        bases = Some(dests);
        operands = &operands[2..];
    }
    let op_refs: Vec<&str> = operands.iter().map(String::as_str).collect();
    if op_refs.as_slice() != ["rev-parse", "--show-toplevel"] {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let Some(ref env) = state.environment else {
        return Err(ExpandErr::Deferred);
    };
    if ["GIT_DIR", "GIT_WORK_TREE"].iter().any(|&name| {
        state.bindings.contains_key(name) || env.get(name).is_some_and(|v| !v.is_empty())
    }) {
        return Ok(vec![ValueItem::Dynamic]);
    }
    let resolved_bases = match bases {
        Some(b) => b,
        None => match state.cwd_values()? {
            Some(c) => c,
            None => return Err(ExpandErr::Unenumerable),
        },
    };
    Ok(dedupe_values(
        resolved_bases
            .iter()
            .map(|b| ValueItem::Literal(git_toplevel(b))),
    ))
}

fn joined_output(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
    separator: &str,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let mut outputs: Vec<(Vec<String>, BTreeSet<String>, bool)> =
        vec![(Vec::new(), BTreeSet::new(), false)];
    for raw in raws {
        let alts = expand_word(raw, state, home, true, false)?.fields();
        if alts.iter().any(|(fields, _)| fields.iter().any(|f| f.glob)) {
            return Ok(vec![ValueItem::Dynamic]);
        }
        let mut next = Vec::new();
        for (texts, names, trusted) in &outputs {
            for (fields, uncertain) in &alts {
                let mut t = texts.clone();
                t.extend(fields.iter().map(|f| f.text.clone()));
                let mut n = names.clone();
                n.extend(uncertain.iter().cloned());
                for f in fields {
                    n.extend(f.names.iter().cloned());
                }
                let tr = *trusted || fields.iter().any(|f| f.trusted);
                next.push((t, n, tr));
                if next.len() > DELETE_BINDING_CAP {
                    return Err(ExpandErr::Overflowed);
                }
            }
        }
        outputs = next;
    }
    Ok(dedupe_values(outputs.into_iter().map(
        |(texts, names, trusted)| field_value(&texts.join(separator), &names, false, trusted),
    )))
}

fn mapped_output<F>(
    raw: &str,
    state: &DeleteGuardState,
    home: &str,
    func: F,
    of_unknown: ValueItem,
) -> Result<Vec<ValueItem>, ExpandErr>
where
    F: Fn(&str) -> String,
{
    let mut out = Vec::new();
    for value in expand_word(raw, state, home, false, false)?.values() {
        if matches!(value, ValueItem::Dynamic | ValueItem::Trusted) {
            out.push(of_unknown.clone());
            continue;
        }
        let Some((text, names, glob)) = split_value(&value) else {
            out.push(of_unknown.clone());
            continue;
        };
        if glob {
            out.push(of_unknown.clone());
        } else {
            out.push(field_value(&func(&text), &names, false, false));
        }
    }
    Ok(dedupe_values(out))
}

fn posix_dirname_shell(path: &str) -> String {
    let stripped = path.trim_end_matches('/');
    if stripped.is_empty() {
        return if !path.is_empty() {
            "/".into()
        } else {
            ".".into()
        };
    }
    let Some((left, _)) = stripped.rsplit_once('/') else {
        return ".".into();
    };
    let left_trimmed = left.trim_end_matches('/');
    if left_trimmed.is_empty() {
        "/".into()
    } else {
        left_trimmed.to_owned()
    }
}

fn posix_basename_shell(path: &str, suffix: &str) -> String {
    let stripped = path.trim_end_matches('/');
    if stripped.is_empty() {
        return if !path.is_empty() {
            "/".into()
        } else {
            String::new()
        };
    }
    let base = stripped.rsplit('/').next().unwrap_or(stripped);
    if !suffix.is_empty() && base != suffix {
        if let Some(trimmed) = base.strip_suffix(suffix) {
            return trimmed.to_owned();
        }
    }
    base.to_owned()
}

fn git_toplevel(directory: &str) -> String {
    let mut current = posix_normpath(directory);
    loop {
        if lexists(&posix_join(&current, ".git")) {
            return current;
        }
        let parent = posix_dirname(&current);
        if parent == current {
            return String::new();
        }
        current = parent;
    }
}

fn directory_output(
    state: &DeleteGuardState,
    words: &[String],
    home: &str,
    after_success: bool,
) -> Result<Vec<ValueItem>, ExpandErr> {
    let literal: Vec<String> = words.iter().map(|w| literal_command_word(w)).collect();
    let operands = directory_operands(&literal, words);
    let (destinations, stays) = match cd_destinations(state, &operands, home) {
        Ok(res) => res,
        Err(ExpandErr::Unenumerable) => return Ok(vec![ValueItem::Dynamic]),
        Err(e) => return Err(e),
    };
    let mut printed: Vec<ValueItem> = destinations.into_iter().map(ValueItem::Literal).collect();
    if stays || !after_success {
        let Some(cwds) = state.cwd_values()? else {
            return Err(ExpandErr::Unenumerable);
        };
        printed.extend(cwds.into_iter().map(ValueItem::Literal));
    }
    if after_success {
        printed.push(ValueItem::Literal(String::new()));
    }
    Ok(dedupe_values(printed))
}

fn script_texts(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
    heredoc: bool,
) -> Result<Option<Vec<String>>, ExpandErr> {
    let mut expansion = WordExpansion::new(false);
    for (pos, raw) in raws.iter().enumerate() {
        if pos > 0 {
            expansion.literal(" ", true);
        }
        let vals = match expand_word(raw, state, home, false, heredoc) {
            Ok(w) => w.values(),
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        };
        match expansion.splice(&vals, None, true, state) {
            Ok(()) => {}
            Err(ExpandErr::Deferred) => return Err(ExpandErr::Deferred),
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => return Ok(None),
        }
    }
    Ok(Some(dedupe_strings(expansion.values().iter().map(text_of))))
}

fn resolve_delete_value(raw: &str, state: &DeleteGuardState, home: &str) -> BindingVal {
    match expand_word(raw, state, home, false, false) {
        Ok(w) => value_set(w.values()),
        Err(ExpandErr::Deferred) => BindingVal::Deferred,
        Err(ExpandErr::Overflowed) => BindingVal::Overflow,
        Err(ExpandErr::Unenumerable) => BindingVal::Dynamic,
    }
}

pub fn could_run_delete(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    for word in ["rm", "unlink"] {
        let mut search = 0usize;
        while let Some(rel) = text[search..].find(word) {
            let start = search + rel;
            let mut end = start + word.len();
            if word == "rm" && text[end..].starts_with("dir") {
                end += 3;
            }
            let left_joins = start > 0 && {
                let prev = text[..start].chars().next_back().expect("prev");
                joins_word(prev)
            };
            let right_joins = end < bytes.len() && {
                let next = text[end..].chars().next().expect("next");
                joins_word(next)
            };
            if !left_joins && !right_joins {
                return true;
            }
            search = start + 1;
        }
    }
    false
}

fn joins_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-')
}

fn candidate_depth(path: &str) -> (String, usize) {
    let (raw, glob) = match path.strip_suffix(GLOB_MARK) {
        Some(stripped) => (stripped, true),
        None => (path, false),
    };
    let mut normalized = posix_normpath(raw);
    if glob {
        let mut components: Vec<&str> = normalized.split('/').filter(|c| !c.is_empty()).collect();
        while components
            .last()
            .is_some_and(|c| c.chars().all(|ch| matches!(ch, '*' | '?')))
        {
            components.pop();
        }
        normalized = if components.is_empty() {
            "/".into()
        } else {
            format!("/{}", components.join("/"))
        };
    }
    let depth = normalized.split('/').filter(|c| !c.is_empty()).count();
    (normalized, depth)
}

fn loop_variable(
    header: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> (Option<String>, BindingVal, bool) {
    let words = &header[1..];
    if words.is_empty() || words[0].starts_with("((") {
        return (None, BindingVal::Dynamic, false);
    }
    let mut values: Vec<ValueItem> = Vec::new();
    let mut runs = false;
    if words.get(1).map(String::as_str) != Some("in") {
        let (prefix, tail) = &state.positional;
        for val in prefix {
            match value_tuple(val) {
                Ok(v) => values.extend(v),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(_) => values.push(ValueItem::Dynamic),
            }
        }
        if !tail.is_empty_tuple() {
            match value_tuple(tail) {
                Ok(v) => values.extend(v),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(_) => values.push(ValueItem::Dynamic),
            }
        }
        runs = !prefix.is_empty();
    } else {
        for raw in &words[2..] {
            let alts = match expand_word(raw, state, home, true, false) {
                Ok(w) => w.fields(),
                Err(ExpandErr::Deferred) => {
                    return (Some(words[0].clone()), BindingVal::Deferred, false);
                }
                Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
                    values.push(ValueItem::Dynamic);
                    continue;
                }
            };
            for (fields, uncertain) in &alts {
                for f in fields {
                    values.push(field_value(&f.text, &f.names, f.glob, f.trusted));
                }
                if !uncertain.is_empty() {
                    values.push(ValueItem::Dynamic);
                }
            }
            if alts
                .iter()
                .all(|(fields, uncertain)| !fields.is_empty() && uncertain.is_empty())
            {
                runs = true;
            }
        }
    }
    let deduped = dedupe_values(values);
    let bval = if deduped.len() == 1 && deduped[0] == ValueItem::Dynamic {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(deduped)
    };
    (Some(words[0].clone()), bval, runs && header[0] == "for")
}

// ── State, Exits, Jumps, Traps, EvalContext ─────────────────────────────

type ScriptId = usize;
type DefId = usize;
type ExitId = usize;
type TrapId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ExportState {
    Yes,
    No,
    Maybe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Allexport {
    On,
    Off,
    Maybe,
}

#[derive(Debug, Clone, Default)]
struct Jumps {
    loops: Vec<ExitId>,
    call: Option<ExitId>,
}

#[derive(Debug, Clone)]
struct CdOutcome {
    entered: Option<Vec<String>>,
    old_cwds: Vec<String>,
    old_cwd_lost: bool,
    old_pwd: Option<BindingVal>,
    old_oldpwd: Option<BindingVal>,
}

#[derive(Debug, Clone)]
struct DeleteGuardState {
    bindings: BTreeMap<String, BindingVal>,
    cwds: Vec<String>,
    cwd_given: bool,
    cwd_lost: bool,
    environment: Option<Rc<HashMap<String, String>>>,
    functions: BTreeMap<String, Vec<Option<DefId>>>,
    positional: (Vec<BindingVal>, BindingVal),
    zero: BindingVal,
    exports: BTreeMap<String, ExportState>,
    allexport: Allexport,
    exported_functions: BTreeSet<String>,
    aliases: BTreeMap<String, Vec<String>>,
    traps: Vec<TrapId>,
    // Position-only fields (not assigned by `assign`, not compared in `signature`)
    jumps: Jumps,
    calls: BTreeSet<DefId>,
    alias_active: BTreeSet<String>,
    elsewhere: bool,
    cd_outcome: Option<CdOutcome>,
    home: String,
}

#[derive(Debug, PartialEq, Eq)]
struct StateSignature {
    bindings: BTreeMap<String, ComparableVal>,
    cwds: BTreeSet<String>,
    cwd_lost: bool,
    functions: BTreeMap<String, BTreeSet<Option<DefId>>>,
    positional_prefix: Vec<ComparableVal>,
    positional_tail: ComparableVal,
    zero: ComparableVal,
    exports: BTreeMap<String, ExportState>,
    exported_functions: BTreeSet<String>,
    allexport: Allexport,
    aliases: BTreeMap<String, BTreeSet<String>>,
    traps: BTreeSet<TrapId>,
}

impl DeleteGuardState {
    fn new(
        cwd: Option<&str>,
        environment: Option<Rc<HashMap<String, String>>>,
        home: String,
    ) -> Self {
        let start = cwd
            .filter(|c| !c.is_empty() && c.starts_with('/'))
            .map(posix_normpath);
        let cwd_given = start.is_some();
        let cwds = start.into_iter().collect();
        Self {
            bindings: BTreeMap::new(),
            cwds,
            cwd_given,
            cwd_lost: false,
            environment,
            functions: BTreeMap::new(),
            positional: (Vec::new(), BindingVal::Values(Vec::new())),
            zero: BindingVal::Values(vec![ValueItem::Trusted]),
            exports: BTreeMap::new(),
            allexport: Allexport::Off,
            exported_functions: BTreeSet::new(),
            aliases: BTreeMap::new(),
            traps: Vec::new(),
            jumps: Jumps::default(),
            calls: BTreeSet::new(),
            alias_active: BTreeSet::new(),
            elsewhere: false,
            cd_outcome: None,
            home,
        }
    }

    fn branch(&self) -> Self {
        self.clone()
    }

    fn fork(&self) -> Self {
        let mut c = self.clone();
        c.jumps = Jumps::default();
        c.traps.clear();
        c
    }

    fn child(&self, positional: (Vec<BindingVal>, BindingVal), zero: BindingVal) -> Self {
        let mut c = self.fork();
        c.zero = zero;
        c.bindings.clear();
        c.exports.clear();
        let mut names = Vec::new();
        let mut seen = HashSet::new();
        for k in self.bindings.keys().chain(self.exports.keys()) {
            if seen.insert(k.clone()) {
                names.push(k.clone());
            }
        }
        for name in names {
            let exported = self.exported(&name);
            match exported {
                ExportState::Maybe => {
                    let fallback = if self.environment.is_none() {
                        BindingVal::Deferred
                    } else {
                        BindingVal::Values(vec![ValueItem::Literal(String::new())])
                    };
                    c.bindings
                        .insert(name.clone(), join_values(&self.held(&name), &fallback));
                    c.exports.insert(name, ExportState::Yes);
                }
                ExportState::Yes => {
                    c.bindings.insert(name.clone(), self.held(&name));
                    c.exports.insert(name, ExportState::Yes);
                }
                ExportState::No => {
                    if self.environment.is_none()
                        || self
                            .environment
                            .as_ref()
                            .is_some_and(|e| e.contains_key(&name))
                    {
                        c.bindings.insert(
                            name,
                            BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                        );
                    }
                }
            }
        }
        let mut child_funcs = BTreeMap::new();
        for name in &self.exported_functions {
            if let Some(defs) = self.functions.get(name) {
                child_funcs.insert(name.clone(), defs.clone());
            }
        }
        c.exported_functions = child_funcs.keys().cloned().collect();
        c.functions = child_funcs;
        c.positional = positional;
        c.allexport = Allexport::Off;
        c.aliases.clear();
        c.calls.clear();
        c.alias_active.clear();
        c
    }

    fn exported(&self, name: &str) -> ExportState {
        if let Some(&exp) = self.exports.get(name) {
            return exp;
        }
        match &self.environment {
            None => ExportState::Maybe,
            Some(env) => {
                if env.contains_key(name) {
                    ExportState::Yes
                } else {
                    ExportState::No
                }
            }
        }
    }

    fn assign(&mut self, other: DeleteGuardState) {
        self.bindings = other.bindings;
        self.cwds = other.cwds;
        self.cwd_given = other.cwd_given;
        self.cwd_lost = other.cwd_lost;
        self.environment = other.environment;
        self.functions = other.functions;
        self.positional = other.positional;
        self.zero = other.zero;
        self.exports = other.exports;
        self.allexport = other.allexport;
        self.exported_functions = other.exported_functions;
        self.aliases = other.aliases;
        self.traps = other.traps;
    }

    fn join(&mut self, other: &DeleteGuardState) {
        let binding_names: Vec<String> = self
            .bindings
            .keys()
            .chain(other.bindings.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for name in binding_names {
            let merged = join_values(&self.held(&name), &other.held(&name));
            self.bindings.insert(name, merged);
        }
        for cwd in &other.cwds {
            if !self.cwds.contains(cwd) {
                self.cwds.push(cwd.clone());
            }
        }
        self.cwds.truncate(CWD_CAP);
        self.cwd_lost = self.cwd_lost || other.cwd_lost;

        let func_names: BTreeSet<String> = self
            .functions
            .keys()
            .chain(other.functions.keys())
            .cloned()
            .collect();
        for name in func_names {
            let mut combined = self
                .functions
                .get(&name)
                .cloned()
                .unwrap_or_else(|| vec![None]);
            let theirs = other
                .functions
                .get(&name)
                .cloned()
                .unwrap_or_else(|| vec![None]);
            for d in theirs {
                if !combined.contains(&d) {
                    combined.push(d);
                }
            }
            self.functions.insert(name, combined);
        }

        self.positional = join_positional(&self.positional, &other.positional);

        let exp_names: BTreeSet<String> = self
            .exports
            .keys()
            .chain(other.exports.keys())
            .cloned()
            .collect();
        for name in exp_names {
            let mine = self.exported(&name);
            let theirs = other.exported(&name);
            self.exports.insert(
                name,
                if mine == theirs {
                    mine
                } else {
                    ExportState::Maybe
                },
            );
        }

        self.exported_functions
            .extend(other.exported_functions.iter().cloned());

        let alias_names: BTreeSet<String> = self
            .aliases
            .keys()
            .chain(other.aliases.keys())
            .cloned()
            .collect();
        for name in alias_names {
            let mut combined = self.aliases.get(&name).cloned().unwrap_or_default();
            if let Some(theirs) = other.aliases.get(&name) {
                for t in theirs {
                    if !combined.contains(t) {
                        combined.push(t.clone());
                    }
                }
            }
            self.aliases.insert(name, combined);
        }

        if self.allexport != other.allexport {
            self.allexport = Allexport::Maybe;
        }

        for &watch in &other.traps {
            if !self.traps.contains(&watch) {
                self.traps.push(watch);
            }
        }
    }

    fn signature(&self) -> StateSignature {
        StateSignature {
            bindings: self
                .bindings
                .iter()
                .map(|(k, v)| (k.clone(), v.comparable()))
                .collect(),
            cwds: self.cwds.iter().cloned().collect(),
            cwd_lost: self.cwd_lost,
            functions: self
                .functions
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().copied().collect()))
                .collect(),
            positional_prefix: self
                .positional
                .0
                .iter()
                .map(BindingVal::comparable)
                .collect(),
            positional_tail: self.positional.1.comparable(),
            zero: self.zero.comparable(),
            exports: self.exports.clone(),
            exported_functions: self.exported_functions.clone(),
            allexport: self.allexport,
            aliases: self
                .aliases
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            traps: self.traps.iter().copied().collect(),
        }
    }

    fn held(&self, name: &str) -> BindingVal {
        if let Some(v) = self.bindings.get(name) {
            return v.clone();
        }
        match &self.environment {
            None => BindingVal::Deferred,
            Some(env) => {
                let s = env.get(name).cloned().unwrap_or_default();
                BindingVal::Values(vec![ValueItem::Literal(s)])
            }
        }
    }

    fn get_value(&self, name: &str) -> Result<BindingVal, ExpandErr> {
        let v = self.held(name);
        if matches!(v, BindingVal::Deferred) {
            return Err(ExpandErr::Deferred);
        }
        Ok(v)
    }

    fn positional_value(&self, number: usize) -> BindingVal {
        let (prefix, tail) = &self.positional;
        if number >= 1 && number <= prefix.len() {
            return prefix[number - 1].clone();
        }
        let empty = BindingVal::Values(vec![ValueItem::Literal(String::new())]);
        if tail.is_empty_tuple() {
            empty
        } else {
            join_values(tail, &empty)
        }
    }

    fn cwd_values(&self) -> Result<Option<Vec<String>>, ExpandErr> {
        if !self.cwd_given && (self.cwd_lost || self.cwds.is_empty()) {
            return Err(ExpandErr::Deferred);
        }
        if self.cwd_lost || self.cwds.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.cwds.clone()))
    }
}

fn join_positional(
    mine: &(Vec<BindingVal>, BindingVal),
    theirs: &(Vec<BindingVal>, BindingVal),
) -> (Vec<BindingVal>, BindingVal) {
    let (mine_prefix, mine_tail) = mine;
    let (their_prefix, their_tail) = theirs;
    let shared = mine_prefix.len().min(their_prefix.len());
    let prefix: Vec<BindingVal> = (0..shared)
        .map(|i| join_values(&mine_prefix[i], &their_prefix[i]))
        .collect();
    let mut rest: Vec<&BindingVal> = mine_prefix[shared..].iter().collect();
    rest.extend(their_prefix[shared..].iter());
    let mut tail = if !rest.is_empty() {
        BindingVal::Values(vec![ValueItem::Literal(String::new())])
    } else {
        BindingVal::Values(Vec::new())
    };
    for v in rest {
        tail = join_values(&tail, v);
    }
    if !mine_tail.is_empty_tuple() {
        tail = join_values(&tail, mine_tail);
    }
    if !their_tail.is_empty_tuple() {
        tail = join_values(&tail, their_tail);
    }
    (prefix, tail)
}

fn positional_from(
    raws: &[String],
    state: &DeleteGuardState,
    home: &str,
) -> (Vec<BindingVal>, BindingVal) {
    let mut prefix: Vec<BindingVal> = Vec::new();
    let mut tail = BindingVal::Values(Vec::new());
    for raw in raws {
        let alts = match expand_word(raw, state, home, true, false) {
            Ok(w) => w.fields(),
            Err(ExpandErr::Deferred) => {
                tail = join_values(&tail, &BindingVal::Deferred);
                continue;
            }
            Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
                tail = join_values(&tail, &BindingVal::Dynamic);
                continue;
            }
        };
        if tail.is_empty_tuple()
            && alts.iter().all(|(fields, uncertain)| {
                fields.len() == 1 && uncertain.is_empty() && !fields[0].glob
            })
        {
            let vals = dedupe_values(alts.iter().map(|(fields, _)| {
                let f = &fields[0];
                field_value(&f.text, &f.names, f.glob, f.trusted)
            }));
            prefix.push(value_set(vals));
            continue;
        }
        let mut values = Vec::new();
        for (fields, _) in &alts {
            for f in fields {
                values.push(field_value(&f.text, &f.names, f.glob, f.trusted));
            }
        }
        if alts.iter().any(|(_, uncertain)| !uncertain.is_empty()) {
            values.push(ValueItem::Dynamic);
        }
        if !values.is_empty() {
            let vs = value_set(dedupe_values(values));
            tail = join_values(&tail, &vs);
        }
    }
    (prefix, tail)
}

fn shift_positional(state: &mut DeleteGuardState, count: Option<usize>) {
    let (prefix, tail) = std::mem::replace(
        &mut state.positional,
        (Vec::new(), BindingVal::Values(Vec::new())),
    );
    match count {
        None => {
            let mut rest = BindingVal::Values(Vec::new());
            let mut has_any = false;
            for v in &prefix {
                rest = if has_any {
                    join_values(&rest, v)
                } else {
                    has_any = true;
                    v.clone()
                };
            }
            if !tail.is_empty_tuple() {
                rest = if has_any {
                    join_values(&rest, &tail)
                } else {
                    has_any = true;
                    tail
                };
            }
            let new_tail = if has_any {
                join_values(
                    &rest,
                    &BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                )
            } else {
                BindingVal::Values(Vec::new())
            };
            state.positional = (Vec::new(), new_tail);
        }
        Some(n) => {
            if n <= prefix.len() {
                state.positional = (prefix[n..].to_vec(), tail);
            } else {
                state.positional = (Vec::new(), tail);
            }
        }
    }
}

#[derive(Default)]
struct Exits {
    breaks: Option<DeleteGuardState>,
    continues: Option<DeleteGuardState>,
    returns: Option<DeleteGuardState>,
    saved: BTreeMap<String, BindingVal>,
}

impl Exits {
    fn reach(&mut self, kind: &str, state: &DeleteGuardState) {
        let slot = match kind {
            "breaks" => &mut self.breaks,
            "continues" => &mut self.continues,
            "returns" => &mut self.returns,
            _ => return,
        };
        match slot {
            None => *slot = Some(state.branch()),
            Some(existing) => existing.join(state),
        }
    }

    fn join_into(&self, state: &mut DeleteGuardState, kinds: &[&str]) {
        for &kind in kinds {
            let slot = match kind {
                "breaks" => &self.breaks,
                "continues" => &self.continues,
                "returns" => &self.returns,
                _ => &None,
            };
            if let Some(reached) = slot {
                state.join(reached);
            }
        }
    }
}

struct TrapWatch {
    text: String,
    seen: Option<DeleteGuardState>,
}

impl TrapWatch {
    fn observe(&mut self, state: &DeleteGuardState) {
        match &mut self.seen {
            None => self.seen = Some(state.branch()),
            Some(existing) => existing.join(state),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SubScriptKey {
    Nested(ScriptId, usize, usize),
    HeredocNested(ScriptId, usize, usize, usize),
    Subshell(ScriptId, usize),
}

struct FunctionDef {
    body: ControlNode,
    script_id: ScriptId,
}

enum DeleteEvent {
    Operand(String, DeleteGuardState),
    EmptyDirectory(String, DeleteGuardState),
    Opaque(String, usize),
    Recursion(String),
}

struct EvalContext {
    scripts: Vec<Rc<Vec<ShellItem>>>,
    controls: Vec<Option<Rc<Vec<AndOr>>>>,
    parsed_text: HashMap<String, Result<ScriptId, (String, usize)>>,
    subscripts: HashMap<SubScriptKey, ScriptId>,
    views_memo: HashMap<Vec<String>, ProgramViews>,
    defs: Vec<FunctionDef>,
    def_keys: HashMap<(ScriptId, Vec<usize>), DefId>,
    exits: Vec<Exits>,
    traps: Vec<TrapWatch>,
    trap_by_text: HashMap<String, TrapId>,
}

impl EvalContext {
    fn new() -> Self {
        Self {
            scripts: Vec::new(),
            controls: Vec::new(),
            parsed_text: HashMap::new(),
            subscripts: HashMap::new(),
            views_memo: HashMap::new(),
            defs: Vec::new(),
            def_keys: HashMap::new(),
            exits: Vec::new(),
            traps: Vec::new(),
            trap_by_text: HashMap::new(),
        }
    }

    fn register_script(&mut self, items: Vec<ShellItem>) -> ScriptId {
        let id = self.scripts.len();
        let ctrl = control_structure(&items).map(Rc::new);
        self.scripts.push(Rc::new(items));
        self.controls.push(ctrl);
        id
    }

    fn parse_script(&mut self, text: &str) -> Result<ScriptId, (String, usize)> {
        if let Some(res) = self.parsed_text.get(text) {
            return res.clone();
        }
        let res = match parse_shell_structure(text) {
            Ok(items) => Ok(self.register_script(items)),
            Err(err) => {
                let offset = match &err {
                    crate::error::ProjectError::ShellStructureUnknown { offset, .. } => *offset,
                    _ => 0,
                };
                Err((err.to_string(), offset))
            }
        };
        self.parsed_text.insert(text.to_owned(), res.clone());
        res
    }

    fn intern_subscript(&mut self, key: SubScriptKey, items: &[ShellItem]) -> ScriptId {
        if let Some(&id) = self.subscripts.get(&key) {
            return id;
        }
        let id = self.register_script(items.to_vec());
        self.subscripts.insert(key, id);
        id
    }

    fn views(&mut self, words: &[String]) -> ProgramViews {
        if let Some(v) = self.views_memo.get(words) {
            return v.clone();
        }
        let v = program_views(words, 0);
        self.views_memo.insert(words.to_vec(), v.clone());
        v
    }

    fn intern_def(&mut self, script_id: ScriptId, owned: &[usize], body: &ControlNode) -> DefId {
        let key = (script_id, owned.to_vec());
        if let Some(&id) = self.def_keys.get(&key) {
            return id;
        }
        let id = self.defs.len();
        self.defs.push(FunctionDef {
            body: body.clone(),
            script_id,
        });
        self.def_keys.insert(key, id);
        id
    }

    fn new_exits(&mut self) -> ExitId {
        let id = self.exits.len();
        self.exits.push(Exits::default());
        id
    }

    fn intern_trap(&mut self, text: &str) -> TrapId {
        if let Some(&id) = self.trap_by_text.get(text) {
            return id;
        }
        let id = self.traps.len();
        self.traps.push(TrapWatch {
            text: text.to_owned(),
            seen: None,
        });
        self.trap_by_text.insert(text.to_owned(), id);
        id
    }
}

// ── cd / pushd / popd ───────────────────────────────────────────────────

fn directory_operands(literal: &[String], raw: &[String]) -> Vec<String> {
    for pos in 1..literal.len() {
        let word = literal[pos].as_str();
        if word == "--" {
            return raw[pos + 1..].to_vec();
        }
        if !(word.len() > 1
            && word.starts_with('-')
            && word[1..]
                .chars()
                .all(|c| matches!(c, 'L' | 'P' | 'e' | '@')))
        {
            return raw[pos..].to_vec();
        }
    }
    Vec::new()
}

fn searches_cdpath(state: &DeleteGuardState, text: &str) -> bool {
    let first = text.split('/').next().unwrap_or("");
    if matches!(first, "." | "..") {
        return false;
    }
    match state.held("CDPATH") {
        BindingVal::Values(v) => v
            .iter()
            .any(|item| !matches!(item, ValueItem::Literal(s) if s.is_empty())),
        _ => true,
    }
}

fn cdpath_destinations(state: &DeleteGuardState, text: &str) -> Result<Vec<String>, ExpandErr> {
    let value = state.held("CDPATH");
    let BindingVal::Values(items) = value else {
        return Err(ExpandErr::Unenumerable);
    };
    let mut searches = Vec::with_capacity(items.len());
    for item in items {
        let ValueItem::Literal(s) = item else {
            return Err(ExpandErr::Unenumerable);
        };
        searches.push(s);
    }
    if state.cwd_lost || state.cwds.is_empty() {
        state.cwd_values()?;
        return Err(ExpandErr::Unenumerable);
    }
    let mut destinations = Vec::new();
    for cwd in &state.cwds {
        for search in &searches {
            let mut chosen = None;
            for entry in search.split(':') {
                let candidate = posix_normpath(&posix_join(&posix_join(cwd, entry), text));
                if Path::new(&candidate).is_dir() {
                    chosen = Some(candidate);
                    break;
                }
            }
            let final_dest = chosen.unwrap_or_else(|| posix_normpath(&posix_join(cwd, text)));
            destinations.push(final_dest);
        }
    }
    Ok(destinations)
}

fn cd_destinations(
    state: &DeleteGuardState,
    operands: &[String],
    home: &str,
) -> Result<(Vec<String>, bool), ExpandErr> {
    if operands.len() > 1 {
        return Ok((Vec::new(), true));
    }
    let mut raw = if let Some(first) = operands.first() {
        first.as_str()
    } else {
        "\"$HOME\""
    };
    if literal_command_word(raw) == "-" {
        raw = "\"$OLDPWD\"";
    }
    let mut destinations = Vec::new();
    let mut stays = false;
    for (fields, uncertain) in expand_word(raw, state, home, true, false)?.fields() {
        if !uncertain.is_empty() || fields.len() > 1 {
            return Err(ExpandErr::Unenumerable);
        }
        if fields.is_empty() {
            stays = true;
            continue;
        }
        let f = &fields[0];
        if f.trusted || f.glob || !f.names.is_empty() {
            return Err(ExpandErr::Unenumerable);
        }
        if f.text.is_empty() {
            stays = true;
        } else if f.text.starts_with('/') {
            destinations.push(posix_normpath(&f.text));
        } else if searches_cdpath(state, &f.text) {
            destinations.extend(cdpath_destinations(state, &f.text)?);
        } else if state.cwd_lost || state.cwds.is_empty() {
            state.cwd_values()?;
            return Err(ExpandErr::Unenumerable);
        } else {
            for base in &state.cwds {
                destinations.push(posix_normpath(&posix_join(base, &f.text)));
            }
        }
    }
    Ok((destinations, stays))
}

fn change_directory(state: &mut DeleteGuardState, operands: &[String], home: &str) {
    let destinations = match cd_destinations(state, operands, home) {
        Ok((dests, _stays)) => Some(dests),
        Err(ExpandErr::Unenumerable | ExpandErr::Deferred | ExpandErr::Overflowed) => None,
    };
    if destinations.as_ref().is_some_and(Vec::is_empty) {
        return;
    }
    let old_pwd = if state.bindings.contains_key("PWD") {
        state.held("PWD")
    } else if state.cwd_lost || state.cwds.is_empty() {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(state.cwds.iter().cloned().map(ValueItem::Literal).collect())
    };
    let entered = destinations.as_ref().map(|d| {
        let mut ded = dedupe_strings(d.iter().cloned());
        ded.truncate(CWD_CAP);
        ded
    });
    if let Some(ref ent) = entered {
        if ent.iter().all(|p| Path::new(p).is_dir()) {
            state.bindings.insert("OLDPWD".into(), old_pwd);
            if state.bindings.contains_key("PWD") {
                state.bindings.insert(
                    "PWD".into(),
                    BindingVal::Values(ent.iter().cloned().map(ValueItem::Literal).collect()),
                );
            }
            state.cwds = ent.clone();
            state.cwd_lost = false;
            return;
        }
    }
    state.cd_outcome = Some(CdOutcome {
        entered,
        old_cwds: state.cwds.clone(),
        old_cwd_lost: state.cwd_lost,
        old_pwd: state.bindings.get("PWD").cloned(),
        old_oldpwd: state.bindings.get("OLDPWD").cloned(),
    });
    let next_oldpwd = join_values(&state.held("OLDPWD"), &old_pwd);
    state.bindings.insert("OLDPWD".into(), next_oldpwd);
    if let Some(cur_pwd) = state.bindings.get("PWD").cloned() {
        let dest_val = match &destinations {
            None => BindingVal::Dynamic,
            Some(d) => BindingVal::Values(
                dedupe_strings(d.iter().cloned())
                    .into_iter()
                    .map(ValueItem::Literal)
                    .collect(),
            ),
        };
        state
            .bindings
            .insert("PWD".into(), join_values(&cur_pwd, &dest_val));
    }
    match destinations {
        None => state.cwd_lost = true,
        Some(d) => {
            let mut combined = d;
            combined.extend(state.cwds.iter().cloned());
            let mut ded = dedupe_strings(combined);
            ded.truncate(CWD_CAP);
            state.cwds = ded;
        }
    }
}

// ── Control-flow event walker ───────────────────────────────────────────

fn command_events(
    root_script: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
) -> Vec<DeleteEvent> {
    let mut events = Vec::new();
    delete_events(root_script, state, ctx, Some(&mut events));
    let mut judged: HashSet<TrapId> = HashSet::new();
    while judged.len() < ctx.traps.len() {
        let total = ctx.traps.len();
        for trap_id in 0..total {
            if judged.insert(trap_id) {
                let text = ctx.traps[trap_id].text.clone();
                if let Some(seen) = ctx.traps[trap_id].seen.as_ref() {
                    let mut forked = seen.fork();
                    delete_text_events(&text, &mut forked, ctx, Some(&mut events));
                }
            }
        }
    }
    events
}

fn delete_text_events(
    text: &str,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    match ctx.parse_script(text) {
        Err((_, offset)) => {
            if could_run_delete(text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text.to_owned(), offset));
                }
            }
        }
        Ok(script_id) => delete_events(script_id, state, ctx, events),
    }
}

fn delete_events(
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let ctrl = ctx.controls[script_id].clone();
    match ctrl {
        None => unstructured_events(script_id, state, ctx, events),
        Some(and_ors) => list_events(&and_ors, script_id, state, ctx, events),
    }
}

fn list_events(
    script: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    for and_or in script {
        if and_or.background {
            let mut forked = state.fork();
            and_or_events(and_or, script_id, &mut forked, ctx, events.as_deref_mut());
        } else {
            and_or_events(and_or, script_id, state, ctx, events.as_deref_mut());
        }
    }
}

fn and_or_events(
    and_or: &AndOr,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let Some(((_, first), rest)) = and_or.pipelines.split_first() else {
        return;
    };
    if rest.is_empty() {
        pipeline_events(first, script_id, state, ctx, events);
        return;
    }
    state.cd_outcome = None;
    pipeline_events(first, script_id, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    let (mut succeeded, mut failed) = outcomes_after(first, &items, state.branch());
    // Wait: `succeeded` is `Some(s)`, `failed` is `Some(f)`
    for (operator, pipeline) in rest {
        let Some(mut runs) = (if operator == "&&" {
            succeeded.take()
        } else {
            failed.take()
        }) else {
            continue;
        };
        let leaves = pipeline_leaves(pipeline, &runs);
        runs.cd_outcome = None;
        pipeline_events(pipeline, script_id, &mut runs, ctx, events.as_deref_mut());
        let (ran_ok, ran_failed) = if leaves {
            (None, None)
        } else {
            outcomes_after(pipeline, &items, runs)
        };
        if operator == "&&" {
            succeeded = ran_ok;
            failed = union_states(failed, ran_failed);
        } else {
            succeeded = union_states(succeeded, ran_ok);
            failed = ran_failed;
        }
    }
    if let Some(final_state) = union_states(succeeded, failed) {
        state.assign(final_state);
    }
}

fn outcomes_after(
    pipeline: &Pipeline,
    items: &[ShellItem],
    mut state: DeleteGuardState,
) -> (Option<DeleteGuardState>, Option<DeleteGuardState>) {
    let outcome = state.cd_outcome.take();
    let mut failed = state.branch();
    if let Some(cd) = outcome {
        if pipeline.commands.len() == 1 {
            if let ControlNode::ItemRun { index, words } = &pipeline.commands[0] {
                if let Some(ent) = cd.entered {
                    state.cwds = ent;
                    state.cwd_lost = false;
                }
                failed.cwds = cd.old_cwds;
                failed.cwd_lost = cd.old_cwd_lost;
                match cd.old_pwd {
                    None => {
                        failed.bindings.remove("PWD");
                    }
                    Some(v) => {
                        failed.bindings.insert("PWD".into(), v);
                    }
                }
                match cd.old_oldpwd {
                    None => {
                        failed.bindings.remove("OLDPWD");
                    }
                    Some(v) => {
                        failed.bindings.insert("OLDPWD".into(), v);
                    }
                }
                if is_negated(*index, words.as_deref(), items) {
                    return (Some(failed), Some(state));
                }
            }
        }
    }
    (Some(state), Some(failed))
}

fn is_negated(index: usize, run_words: Option<&[String]>, items: &[ShellItem]) -> bool {
    let ShellItem::SimpleCommand { words, .. } = &items[index] else {
        return false;
    };
    let run_len = run_words.map_or(0, |w| w.len());
    let prefix_len = words.len().saturating_sub(run_len);
    words[..prefix_len]
        .iter()
        .filter(|w| w.as_str() == "!")
        .count()
        % 2
        == 1
}

fn union_states(
    mine: Option<DeleteGuardState>,
    theirs: Option<DeleteGuardState>,
) -> Option<DeleteGuardState> {
    match (mine, theirs) {
        (None, t) => t,
        (Some(mut m), Some(t)) => {
            m.join(&t);
            Some(m)
        }
        (Some(m), None) => Some(m),
    }
}

fn joined_states(states: Vec<DeleteGuardState>) -> DeleteGuardState {
    let mut iter = states.into_iter();
    let mut joined = iter.next().expect("non-empty states");
    for s in iter {
        joined.join(&s);
    }
    joined
}

fn pipeline_leaves(pipeline: &Pipeline, state: &DeleteGuardState) -> bool {
    if pipeline.commands.len() != 1 {
        return false;
    }
    match &pipeline.commands[0] {
        ControlNode::Compound { kind, parts, .. } => {
            if kind != "group" {
                return false;
            }
            let CompoundParts::Group { body } = parts else {
                return false;
            };
            let Some(last) = body.last() else {
                return false;
            };
            last.pipelines.len() == 1
                && !last.background
                && pipeline_leaves(&last.pipelines[0].1, state)
        }
        ControlNode::ItemRun { words, .. } => {
            let non_assign: Vec<&String> = words
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|w| !assignment_word_re().is_match(w))
                .collect();
            let Some(first) = non_assign.first() else {
                return false;
            };
            let head = literal_command_word(first);
            if head == "exit" {
                return true;
            }
            if head == "return" {
                return state.jumps.call.is_some();
            }
            matches!(head.as_str(), "break" | "continue") && !state.jumps.loops.is_empty()
        }
    }
}

fn pipeline_events(
    pipeline: &Pipeline,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if pipeline.commands.len() == 1 {
        node_events(&pipeline.commands[0], script_id, state, ctx, events);
        return;
    }
    for node in &pipeline.commands {
        let mut forked = state.fork();
        node_events(node, script_id, &mut forked, ctx, events.as_deref_mut());
    }
}

fn node_events(
    node: &ControlNode,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    match node {
        ControlNode::ItemRun { index, words } => {
            item_events(*index, words.as_deref(), script_id, state, ctx, events);
        }
        ControlNode::Compound { kind, parts, items } => {
            for &idx in items {
                nested_events(script_id, idx, state, ctx, events.as_deref_mut());
            }
            match (kind.as_str(), parts) {
                ("group", CompoundParts::Group { body }) => {
                    list_events(body, script_id, state, ctx, events);
                }
                ("if", CompoundParts::If { clauses, else_body }) => {
                    if_events(clauses, else_body.as_deref(), script_id, state, ctx, events);
                }
                ("while" | "until", CompoundParts::Loop { condition, body }) => {
                    while_events(condition, body, script_id, state, ctx, events);
                }
                ("for", CompoundParts::For { header, body }) => {
                    for_events(header, body, script_id, state, ctx, events);
                }
                ("case", CompoundParts::Case { clauses }) => {
                    case_events(clauses, script_id, state, ctx, events);
                }
                ("function", CompoundParts::Function { name, body }) => {
                    if SHELL_CALLED_FUNCTIONS.contains(&name.as_str()) {
                        let mut forked = state.fork();
                        node_events(body, script_id, &mut forked, ctx, events);
                    }
                    let def_id = ctx.intern_def(script_id, items, body);
                    state.functions.insert(name.clone(), vec![Some(def_id)]);
                }
                _ => {}
            }
        }
    }
}

fn nested_events(
    script_id: ScriptId,
    item_idx: usize,
    state: &DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items = ctx.scripts[script_id].clone();
    let item = &items[item_idx];
    for (k, sub) in item.nested().iter().enumerate() {
        let sub_id = ctx.intern_subscript(SubScriptKey::Nested(script_id, item_idx, k), sub);
        let mut forked = state.fork();
        delete_events(sub_id, &mut forked, ctx, events.as_deref_mut());
    }
    for (h, hd) in item.heredocs().iter().enumerate() {
        for (k, sub) in hd.nested.iter().enumerate() {
            let sub_id =
                ctx.intern_subscript(SubScriptKey::HeredocNested(script_id, item_idx, h, k), sub);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events.as_deref_mut());
        }
    }
}

fn item_events(
    index: usize,
    run_words: Option<&[String]>,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    nested_events(script_id, index, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    match &items[index] {
        ShellItem::Subshell { body, .. } => {
            let sub_id = ctx.intern_subscript(SubScriptKey::Subshell(script_id, index), body);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events);
        }
        ShellItem::SimpleCommand { .. } => {
            let words = run_words.unwrap_or(&[]);
            command_run_events(&items, index, words, state, ctx, events);
        }
        _ => {}
    }
    for &trap_id in &state.traps {
        ctx.traps[trap_id].observe(state);
    }
}

fn command_run_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let aliased = alias_expansions(words, state);
    if let Some(ref exps) = aliased {
        if exps.is_empty() {
            unaliased_run_events(items, index, words, state, ctx, events);
            return;
        }
    }
    let exp_list = match aliased {
        None => {
            let mut lines = vec![words.join(" ")];
            for vals in state.aliases.values() {
                lines.extend(vals.iter().cloned());
            }
            let text = lines.join("\n");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
            Vec::new()
        }
        Some(v) => v,
    };
    let mut outcomes = Vec::new();
    for (text, names) in exp_list {
        let mut path = state.branch();
        path.alias_active.extend(names);
        alias_text_events(items, index, &text, &mut path, ctx, events.as_deref_mut());
        path.alias_active = state.alias_active.clone();
        outcomes.push(path);
    }
    let mut plain = state.branch();
    unaliased_run_events(items, index, words, &mut plain, ctx, events);
    outcomes.push(plain);
    state.assign(joined_states(outcomes));
}

fn alias_text_events(
    items: &[ShellItem],
    index: usize,
    text: &str,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if let Ok(parsed_id) = ctx.parse_script(text) {
        let parsed = ctx.scripts[parsed_id].clone();
        if parsed.len() == 1 {
            if let ShellItem::SimpleCommand {
                words: pwords,
                redirects,
                heredocs,
                nested,
                ..
            } = &parsed[0]
            {
                if redirects.is_empty() && heredocs.is_empty() && nested.is_empty() {
                    let mut alt_items = items.to_vec();
                    if let ShellItem::SimpleCommand { words, .. } = &mut alt_items[index] {
                        *words = pwords.clone();
                    }
                    command_run_events(&alt_items, index, pwords, state, ctx, events);
                    return;
                }
            }
        }
    }
    delete_text_events(text, state, ctx, events.as_deref_mut());
    for body in stdin_texts(&items[index]) {
        if could_run_delete(&body) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(body, 0));
            }
        }
    }
}

fn alias_expansions(
    words: &[String],
    state: &DeleteGuardState,
) -> Option<Vec<(String, BTreeSet<String>)>> {
    if state.aliases.is_empty() {
        return Some(Vec::new());
    }
    let mut count = 0usize;
    while count < words.len() && assignment_word_re().is_match(&words[count]) {
        count += 1;
    }
    let mut pending: Vec<(Vec<String>, usize, BTreeSet<String>)> =
        vec![(words[..count].to_vec(), count, BTreeSet::new())];
    let mut expansions: Vec<(String, BTreeSet<String>)> = Vec::new();
    while let Some((head, pos, used)) = pending.pop() {
        let word = words.get(pos).map(String::as_str);
        let values: Vec<String> = match word {
            Some(w) if !used.contains(w) && !state.alias_active.contains(w) => {
                state.aliases.get(w).cloned().unwrap_or_default()
            }
            _ => Vec::new(),
        };
        if !used.is_empty() {
            let mut full = head.clone();
            full.extend(words[pos..].iter().cloned());
            expansions.push((full.join(" "), used.clone()));
        }
        if let Some(w) = word {
            for val in values {
                let mut next_used = used.clone();
                next_used.insert(w.to_owned());
                if val.ends_with(' ') || val.ends_with('\t') {
                    let mut next_head = head.clone();
                    next_head.push(val);
                    pending.push((next_head, pos + 1, next_used));
                } else {
                    let mut full = head.clone();
                    full.push(val);
                    full.extend(words[pos + 1..].iter().cloned());
                    expansions.push((full.join(" "), next_used));
                }
            }
        }
        if expansions.len() + pending.len() > DELETE_BINDING_CAP {
            return None;
        }
    }
    Some(expansions)
}

fn unaliased_run_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let prev_elsewhere = state.elsewhere;
    if !prev_elsewhere
        && words
            .iter()
            .any(|w| FOREIGN_FILESYSTEM_RUNNERS.contains(&w.as_str()))
    {
        state.elsewhere = true;
    }
    if let Some(position) = expanding_program_word(words, ctx) {
        expanded_command_events(items, index, words, position, state, ctx, events);
    } else {
        shell_input_events(items, index, words, state, ctx, events.as_deref_mut());
        simple_command_events(words, state, ctx, events);
    }
    state.elsewhere = prev_elsewhere;
}

fn program_word_expands(raw: &str) -> bool {
    if shell_source_has_expansion(raw, false) {
        return true;
    }
    if raw.contains('{') {
        match brace_variants(raw) {
            Ok(Some(_)) | Err(ExpandErr::Overflowed) => return true,
            _ => {}
        }
    }
    false
}

fn expanding_program_word(words: &[String], ctx: &mut EvalContext) -> Option<usize> {
    if !words
        .iter()
        .any(|w| w.contains('$') || w.contains('`') || w.contains('{'))
    {
        return None;
    }
    let ProgramViews::Known(views) = ctx.views(words) else {
        return None;
    };
    for (_lit, raw) in &views {
        if raw.is_empty() || !program_word_expands(&raw[0]) {
            continue;
        }
        if raw.len() <= words.len() {
            for start in (0..=words.len() - raw.len()).rev() {
                if &words[start..start + raw.len()] == raw.as_slice() {
                    return Some(start);
                }
            }
        }
    }
    None
}

fn expanded_command_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    position: usize,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let home = state.home.clone();
    default_assignments(&words[..=position], state, &home);
    let alternatives = match expand_word(&words[position], state, &home, true, false) {
        Ok(w) => Some(w.fields()),
        Err(ExpandErr::Deferred) => return,
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => None,
    };
    let mut unknown = alternatives.is_none();
    let mut choices: Vec<Vec<String>> = Vec::new();
    if let Some(alts) = alternatives {
        for (fields, uncertain) in alts {
            let (made, may_be_unknown) = program_word_choices(&fields, &uncertain);
            choices.extend(made);
            unknown = unknown || may_be_unknown;
        }
    }
    if unknown {
        let text = words.join(" ");
        if could_run_delete(&text) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(text, 0));
            }
        }
    }
    let mut seen_choices = HashSet::new();
    let deduped_choices: Vec<Vec<String>> = choices
        .into_iter()
        .filter(|c| seen_choices.insert(c.clone()))
        .collect();
    if deduped_choices.len() == 1 && !unknown {
        program_choice_events(
            items,
            index,
            words,
            position,
            &deduped_choices[0],
            state,
            ctx,
            events,
        );
        return;
    }
    let mut outcomes = Vec::new();
    if unknown {
        outcomes.push(state.branch());
    }
    for choice in deduped_choices {
        let mut path = state.branch();
        program_choice_events(
            items,
            index,
            words,
            position,
            &choice,
            &mut path,
            ctx,
            events.as_deref_mut(),
        );
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

#[allow(clippy::too_many_arguments)]
fn program_choice_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    position: usize,
    choice: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let mut expanded = Vec::with_capacity(words.len() - 1 + choice.len());
    expanded.extend(words[..position].iter().cloned());
    expanded.extend(choice.iter().cloned());
    expanded.extend(words[position + 1..].iter().cloned());
    let mut alt_items = items.to_vec();
    if let ShellItem::SimpleCommand { words: w, .. } = &mut alt_items[index] {
        *w = expanded.clone();
    }
    unaliased_run_events(&alt_items, index, &expanded, state, ctx, events);
}

fn program_word_choices(
    fields: &[Field],
    uncertain: &BTreeSet<String>,
) -> (Vec<Vec<String>>, bool) {
    let rest: Vec<String> = fields
        .iter()
        .skip(1)
        .filter(|f| !f.trusted)
        .map(requote_field)
        .collect();
    let has_uncertain = !uncertain.is_empty();
    if fields.is_empty() {
        return (
            if has_uncertain {
                Vec::new()
            } else {
                vec![rest]
            },
            has_uncertain,
        );
    }
    let program = &fields[0];
    if program.trusted || !program.names.is_empty() {
        return (Vec::new(), true);
    }
    if program.glob && has_glob(posix_basename(&program.text)) {
        let mut matches = posix_glob(&program.text);
        matches.sort();
        if matches.is_empty() {
            return (Vec::new(), false);
        }
        let mut choice: Vec<String> = matches.iter().map(|m| shell_quoted(m)).collect();
        choice.extend(rest);
        return (vec![choice], false);
    }
    let mut choice = vec![shell_quoted(&program.text)];
    choice.extend(rest);
    (vec![choice], has_uncertain)
}

fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn requote_field(field: &Field) -> String {
    if !field.glob {
        return shell_quoted(&field.text);
    }
    let mut out = String::new();
    let mut buf = String::new();
    for ch in field.text.chars() {
        if matches!(ch, '*' | '?' | '[' | ']') {
            if !buf.is_empty() {
                out.push_str(&shell_quoted(&buf));
                buf.clear();
            }
            out.push(ch);
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        out.push_str(&shell_quoted(&buf));
    }
    out
}

fn if_events(
    clauses: &[(Vec<AndOr>, Vec<AndOr>)],
    else_body: Option<&[AndOr]>,
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let mut outcomes = Vec::new();
    for (condition, body) in clauses {
        list_events(condition, script_id, state, ctx, events.as_deref_mut());
        let mut taken = state.branch();
        list_events(body, script_id, &mut taken, ctx, events.as_deref_mut());
        outcomes.push(taken);
    }
    let mut rest = state.branch();
    if let Some(eb) = else_body {
        list_events(eb, script_id, &mut rest, ctx, events);
    }
    outcomes.push(rest);
    state.assign(joined_states(outcomes));
}

fn in_loop(head: &DeleteGuardState, state: &DeleteGuardState, exit_id: ExitId) -> DeleteGuardState {
    let mut path = head.branch();
    let mut loops = state.jumps.loops.clone();
    loops.push(exit_id);
    path.jumps = Jumps {
        loops,
        call: state.jumps.call,
    };
    path
}

fn loop_head<F>(
    state: &DeleteGuardState,
    exit_id: ExitId,
    ctx: &mut EvalContext,
    mut iteration: F,
) -> DeleteGuardState
where
    F: FnMut(&mut DeleteGuardState, &mut EvalContext),
{
    let mut head = state.branch();
    loop {
        let mut path = in_loop(&head, state, exit_id);
        iteration(&mut path, ctx);
        let mut merged = head.branch();
        merged.join(&path);
        ctx.exits[exit_id].join_into(&mut merged, &["continues"]);
        if merged.signature() == head.signature() {
            return head;
        }
        head = merged;
    }
}

fn while_events(
    condition: &[AndOr],
    body: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        list_events(condition, script_id, path, c, None);
        list_events(body, script_id, path, c, None);
    });
    let mut path = in_loop(&head, state, exit_id);
    list_events(condition, script_id, &mut path, ctx, events.as_deref_mut());
    let mut leaving = path.branch();
    list_events(body, script_id, &mut path, ctx, events);
    ctx.exits[exit_id].join_into(&mut leaving, &["breaks"]);
    state.assign(leaving);
}

fn for_events(
    header: &[String],
    body: &[AndOr],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let (name, values, runs) = loop_variable(header, state, &state.home);
    if values.is_empty_tuple() {
        return;
    }
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        if let Some(ref n) = name {
            path.bindings.insert(n.clone(), values.clone());
        }
        list_events(body, script_id, path, c, None);
    });
    let mut path = in_loop(&head, state, exit_id);
    if let Some(ref n) = name {
        path.bindings.insert(n.clone(), values);
    }
    list_events(body, script_id, &mut path, ctx, events);
    ctx.exits[exit_id].join_into(&mut path, &["continues", "breaks"]);
    if !runs {
        path.join(&head);
    }
    state.assign(path);
}

fn case_events(
    clauses: &[(usize, Vec<AndOr>, String)],
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items = ctx.scripts[script_id].clone();
    let mut outcomes = Vec::new();
    let mut carried: Option<DeleteGuardState> = None;
    let mut matches_all = false;
    for (marker, body, terminator) in clauses {
        let mut path = state.branch();
        if let Some(ref c) = carried {
            path.join(c);
        }
        nested_events(script_id, *marker, &path, ctx, events.as_deref_mut());
        list_events(body, script_id, &mut path, ctx, events.as_deref_mut());
        if let ShellItem::CaseClause { patterns, .. } = &items[*marker] {
            if patterns.iter().any(|p| p == "*") {
                matches_all = true;
            }
        }
        if matches!(terminator.as_str(), ";&" | ";;&") {
            carried = Some(match carried {
                None => path.branch(),
                Some(mut prev) => {
                    prev.join(&path);
                    prev
                }
            });
        }
        outcomes.push(path);
    }
    if !matches_all {
        outcomes.push(state.branch());
    }
    state.assign(joined_states(outcomes));
}

fn unstructured_events(
    script_id: ScriptId,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let items_len = ctx.scripts[script_id].len();
    let exit_id = ctx.new_exits();
    let head = loop_head(state, exit_id, ctx, |path, c| {
        for idx in 0..items_len {
            let mut step = path.branch();
            unstructured_item_events(script_id, idx, &mut step, c, None);
            path.join(&step);
        }
    });
    let mut path = head.branch();
    for idx in 0..items_len {
        let mut step = path.branch();
        unstructured_item_events(script_id, idx, &mut step, ctx, events.as_deref_mut());
        path.join(&step);
    }
    state.assign(path);
}

fn unstructured_item_events(
    script_id: ScriptId,
    index: usize,
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    nested_events(script_id, index, state, ctx, events.as_deref_mut());
    let items = ctx.scripts[script_id].clone();
    match &items[index] {
        ShellItem::Subshell { body, .. } => {
            let sub_id = ctx.intern_subscript(SubScriptKey::Subshell(script_id, index), body);
            let mut forked = state.fork();
            delete_events(sub_id, &mut forked, ctx, events);
        }
        ShellItem::SimpleCommand {
            words: raw_words, ..
        } => {
            let mut words = raw_words.clone();
            while words
                .first()
                .is_some_and(|w| UNPAIRED_SYNTAX.contains(&w.as_str()))
            {
                words.remove(0);
            }
            if matches!(words.first().map(String::as_str), Some("for" | "select")) {
                shell_input_events(&items, index, &words, state, ctx, events);
                let (name, values, _runs) = loop_variable(&words, state, &state.home);
                if let Some(n) = name {
                    if !values.is_empty_tuple() {
                        state.bindings.insert(n, values);
                    }
                }
                return;
            }
            command_run_events(&items, index, &words, state, ctx, events);
        }
        _ => {}
    }
}

// ── Shell inputs, printed scripts, command environment ──────────────────

fn shell_input_events(
    items: &[ShellItem],
    index: usize,
    words: &[String],
    state: &DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let ProgramViews::Known(views) = ctx.views(words) else {
        for text in stdin_texts(&items[index]) {
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
        }
        return;
    };
    let home = &state.home;
    for source in shell_source_scripts(items, index, &views) {
        let Some((text, is_literal)) = source.script else {
            if could_run_delete(&source.raw) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(source.raw, 0));
                }
            }
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let texts = if !is_literal {
            match script_texts(
                std::slice::from_ref(&source.raw),
                state,
                home,
                source.heredoc,
            ) {
                Ok(t) => t,
                Err(ExpandErr::Deferred) => None,
                Err(_) => None,
            }
        } else {
            None
        };
        let positional = if source.arguments.len() > 1 {
            positional_from(&source.arguments[1..], state, home)
        } else {
            (Vec::new(), BindingVal::Values(Vec::new()))
        };
        let zero = if let Some(arg0) = source.arguments.first() {
            resolve_delete_value(arg0, state, home)
        } else {
            BindingVal::Values(vec![ValueItem::Trusted])
        };
        let reader_words: Vec<String> = match &items[source.reader] {
            ShellItem::SimpleCommand { words, .. } => words.clone(),
            _ => Vec::new(),
        };
        let scripts_to_run = match texts {
            Some(ref t) if !t.is_empty() => t.as_slice(),
            _ => std::slice::from_ref(&text),
        };
        for script in scripts_to_run {
            let mut child = state.child(positional.clone(), zero.clone());
            command_environment(&reader_words, state, &mut child, home);
            delete_text_events(script, &mut child, ctx, events.as_deref_mut());
        }
    }
    printed_script_events(items, index, &views, state, home, ctx, events);
}

fn printed_script_events(
    items: &[ShellItem],
    index: usize,
    views: &[ProgramView],
    state: &DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if views.len() != 1 {
        return;
    }
    let (literal, raw) = &views[0];
    let head = posix_basename(&literal[0]);
    if !is_producer(head) || redirects_output(&items[index]) {
        return;
    }
    let Some(reader) = stdin_shell_stage(items, index) else {
        return;
    };
    let printed = match producer_output(head, literal, raw, state, home) {
        Ok(p) => p,
        Err(ExpandErr::Deferred) => return,
        Err(ExpandErr::Unenumerable | ExpandErr::Overflowed) => {
            let text = raw.join(" ");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
            }
            return;
        }
    };
    let reader_words: Vec<String> = match &items[reader] {
        ShellItem::SimpleCommand { words, .. } => words.clone(),
        _ => Vec::new(),
    };
    for value in printed {
        let text = text_of(&value);
        if !text.trim().is_empty() {
            let mut child = state.child(
                (Vec::new(), BindingVal::Values(Vec::new())),
                BindingVal::Values(vec![ValueItem::Trusted]),
            );
            command_environment(&reader_words, state, &mut child, home);
            delete_text_events(&text, &mut child, ctx, events.as_deref_mut());
        }
    }
}

fn command_environment(
    words: &[String],
    state: &DeleteGuardState,
    child: &mut DeleteGuardState,
    home: &str,
) {
    let mut pos = 0usize;
    while pos < words.len() {
        let word = &words[pos];
        if let Some(caps) = assignment_word_re().captures(word) {
            if caps.get(2).is_none_or(|m| m.as_str().is_empty()) {
                let name = caps.get(1).expect("name").as_str().to_owned();
                let val_start = caps.get(0).expect("m0").end();
                let val = resolve_delete_value(&word[val_start..], state, home);
                child.bindings.insert(name, val);
                pos += 1;
                continue;
            }
        }
        if literal_command_word(word) == "env" {
            pos += 1;
            while pos < words.len() && literal_command_word(&words[pos]).starts_with('-') {
                let opt = literal_command_word(&words[pos]);
                if matches!(opt.as_str(), "-i" | "--ignore-environment" | "-") {
                    child.bindings.clear();
                    child.environment = Some(Rc::new(HashMap::new()));
                } else if matches!(opt.as_str(), "-u" | "--unset") && pos + 1 < words.len() {
                    pos += 1;
                    child.bindings.insert(
                        literal_command_word(&words[pos]),
                        BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                    );
                }
                pos += 1;
            }
            continue;
        }
        return;
    }
}

// ── Simple commands, assignments, builtins, functions ───────────────────

fn simple_command_events(
    words: &[String],
    state: &mut DeleteGuardState,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if words.is_empty() {
        return;
    }
    let home = state.home.clone();
    default_assignments(words, state, &home);
    let mut count = 0usize;
    while count < words.len() && assignment_word_re().is_match(&words[count]) {
        count += 1;
    }
    let prefix = &words[..count];
    let rest = &words[count..];
    if rest.is_empty() {
        for token in prefix {
            assign_word(state, token, &home);
        }
        return;
    }
    let head = literal_command_word(&rest[0]);
    if head.starts_with("((") {
        let names: Vec<String> = shell_identifier_re()
            .find_iter(&head)
            .map(|m| m.as_str().to_owned())
            .collect();
        may_change(state, &names);
        return;
    }
    if !prefix.is_empty()
        && (SPECIAL_BUILTINS.contains(&head.as_str()) || state.functions.contains_key(&head))
    {
        persist_prefix(prefix, state, &home);
    }
    if DECLARATION_BUILTINS.contains(&head.as_str()) {
        declaration_builtin(&head, &rest[1..], state, &home, ctx);
        return;
    }
    if matches!(head.as_str(), "break" | "continue" | "return") {
        jump_builtin(&head, &rest[1..], state, ctx);
        return;
    }
    let views = ctx.views(words);
    match views {
        ProgramViews::Unknown => {
            let text = words.join(" ");
            if could_run_delete(&text) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(text, 0));
                }
                let literal: Vec<String> = words.iter().map(|w| literal_command_word(w)).collect();
                for (start, w) in literal.iter().enumerate() {
                    if DELETE_COMMANDS.contains(&posix_basename(w)) {
                        program_delete_events(
                            &literal[start..],
                            &words[start..],
                            state,
                            &home,
                            ctx,
                            events,
                        );
                        break;
                    }
                }
            }
            return;
        }
        ProgramViews::Known(vs) => {
            for (literal, raw) in &vs {
                program_delete_events(literal, raw, state, &home, ctx, events.as_deref_mut());
            }
        }
    }
    if state.functions.contains_key(&head) {
        function_call_events(&head, &rest[1..], prefix, state, &home, ctx, events);
    }
}

fn assign_word(state: &mut DeleteGuardState, token: &str, home: &str) {
    let Some(caps) = assignment_word_re().captures(token) else {
        return;
    };
    let name = caps.get(1).expect("name").as_str().to_owned();
    let appending = caps.get(2).is_some_and(|m| !m.as_str().is_empty());
    let val_start = caps.get(0).expect("m0").end();
    let value_str = if appending {
        format!("${{{name}}}{}", &token[val_start..])
    } else {
        token[val_start..].to_owned()
    };
    let resolved = resolve_delete_value(&value_str, state, home);
    state.bindings.insert(name.clone(), resolved);
    if state.allexport == Allexport::On {
        state.exports.insert(name, ExportState::Yes);
    } else if state.allexport == Allexport::Maybe && state.exported(&name) != ExportState::Yes {
        state.exports.insert(name, ExportState::Maybe);
    }
}

fn persist_prefix(prefix: &[String], state: &mut DeleteGuardState, home: &str) {
    for token in prefix {
        let Some(caps) = assignment_word_re().captures(token) else {
            continue;
        };
        let name = caps.get(1).expect("name").as_str().to_owned();
        let before = state.held(&name);
        assign_word(state, token, home);
        let after = state
            .bindings
            .get(&name)
            .cloned()
            .unwrap_or(BindingVal::Dynamic);
        state.bindings.insert(name, join_values(&before, &after));
    }
}

fn may_change(state: &mut DeleteGuardState, names: &[String]) {
    for name in names {
        let merged = join_values(&state.held(name), &BindingVal::Dynamic);
        state.bindings.insert(name.clone(), merged);
    }
}

fn set_dynamic(state: &mut DeleteGuardState, names: &[String]) {
    for name in names {
        if shell_identifier_full_re().is_match(name) {
            state.bindings.insert(name.clone(), BindingVal::Dynamic);
        }
    }
}

fn default_assignments(texts: &[String], state: &mut DeleteGuardState, home: &str) {
    for raw in texts {
        for caps in default_assignment_re().captures_iter(raw) {
            let m0 = caps.get(0).expect("m0");
            let Some(end) = parameter_end(raw, m0.start() + 2) else {
                continue;
            };
            if in_single_quotes(raw, m0.start()) {
                continue;
            }
            let name = caps.get(1).expect("name").as_str().to_owned();
            let default_res = expand_word(&raw[m0.end()..end], state, home, false, false);
            let values_res = state.get_value(&name).and_then(|v| value_tuple(&v));
            match (default_res, values_res) {
                (Ok(dw), Ok(values)) => {
                    let default_vals = dw.values();
                    let mut out = Vec::new();
                    for v in values {
                        if may_be_empty(&v) {
                            out.extend(default_vals.iter().cloned());
                        } else {
                            out.push(v);
                        }
                    }
                    state.bindings.insert(name, value_set(dedupe_values(out)));
                }
                _ => {
                    may_change(state, &[name]);
                }
            }
        }
    }
}

fn in_single_quotes(raw: &str, byte_index: usize) -> bool {
    let mut quote: Option<char> = None;
    let mut pos = 0usize;
    while pos < byte_index && pos < raw.len() {
        let ch = raw[pos..].chars().next().expect("char");
        if ch == '\\' && quote != Some('\'') {
            pos += 1;
            if pos < raw.len() {
                let next = raw[pos..].chars().next().expect("char");
                pos += next.len_utf8();
            }
            continue;
        }
        if ch == '\'' && quote != Some('"') {
            quote = if quote == Some('\'') {
                None
            } else {
                Some('\'')
            };
        } else if ch == '"' && quote != Some('\'') {
            quote = if quote == Some('"') { None } else { Some('"') };
        }
        pos += ch.len_utf8();
    }
    quote == Some('\'')
}

fn declaration_builtin(
    head: &str,
    raws: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
) {
    let mut flags: HashSet<String> = HashSet::new();
    let mut operands: &[String] = &[];
    for (pos, raw) in raws.iter().enumerate() {
        let word = literal_command_word(raw);
        if word == "--" {
            operands = &raws[pos + 1..];
            break;
        }
        if word.len() > 1
            && matches!(word.as_bytes()[0], b'-' | b'+')
            && word[1..].chars().all(|c| c.is_alphabetic())
        {
            let prefix = word.chars().next().expect("p");
            for letter in word[1..].chars() {
                flags.insert(format!("{prefix}{letter}"));
            }
            continue;
        }
        operands = &raws[pos..];
        break;
    }
    let exporting = (head == "export" && !flags.contains("-n")) || flags.contains("-x");
    let withdrawing = (head == "export" && flags.contains("-n")) || flags.contains("+x");
    let untracked =
        head != "export" && (flags.contains("-a") || flags.contains("-A") || flags.contains("-n"));
    let local_exit =
        if head == "local" || (matches!(head, "declare" | "typeset") && !flags.contains("-g")) {
            state.jumps.call
        } else {
            None
        };
    for raw in operands {
        let matched = assignment_word_re().captures(raw);
        let name = match &matched {
            Some(c) => c.get(1).expect("name").as_str().to_owned(),
            None => literal_command_word(raw),
        };
        if !shell_identifier_full_re().is_match(&name) {
            continue;
        }
        if flags.contains("-f") {
            if exporting {
                state.exported_functions.insert(name);
            }
            continue;
        }
        if let Some(call_id) = local_exit {
            let held = state.held(&name);
            let exits = &mut ctx.exits[call_id];
            match exits.saved.get(&name).cloned() {
                Some(prev) => {
                    exits.saved.insert(name.clone(), join_values(&prev, &held));
                }
                None => {
                    exits.saved.insert(name.clone(), held);
                }
            }
        }
        if matched.is_some() && untracked {
            state.bindings.insert(name.clone(), BindingVal::Dynamic);
        } else if matched.is_some() {
            assign_word(state, raw, home);
        } else if local_exit.is_some() {
            let merged = join_values(
                &state.held(&name),
                &BindingVal::Values(vec![ValueItem::Literal(String::new())]),
            );
            state.bindings.insert(name.clone(), merged);
        }
        if exporting || withdrawing {
            state.exports.insert(
                name,
                if exporting {
                    ExportState::Yes
                } else {
                    ExportState::No
                },
            );
        }
    }
}

fn jump_builtin(head: &str, arguments: &[String], state: &DeleteGuardState, ctx: &mut EvalContext) {
    if head == "return" {
        if let Some(call_id) = state.jumps.call {
            ctx.exits[call_id].reach("returns", state);
        }
        return;
    }
    let loops = &state.jumps.loops;
    let count_str = arguments.first().map(String::as_str).unwrap_or("1");
    let target_loops: &[ExitId] =
        if !count_str.is_empty() && count_str.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = count_str.parse::<usize>() {
                if n > 0 && !loops.is_empty() {
                    let idx = loops.len().saturating_sub(n);
                    &loops[idx..=idx]
                } else {
                    loops
                }
            } else {
                loops
            }
        } else {
            loops
        };
    let kind = if head == "break" {
        "breaks"
    } else {
        "continues"
    };
    for &exit_id in target_loops {
        ctx.exits[exit_id].reach(kind, state);
    }
}

fn function_call_events(
    name: &str,
    arguments: &[String],
    prefix: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let positional = positional_from(arguments, state, home);
    let defs = state.functions.get(name).cloned().unwrap_or_default();
    let mut outcomes = Vec::new();
    for def_opt in defs {
        let mut path = state.branch();
        match def_opt {
            Some(def_id) if state.calls.contains(&def_id) => {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Recursion(name.to_owned()));
                }
            }
            Some(def_id) => {
                let exit_id = ctx.new_exits();
                path.jumps = Jumps {
                    loops: state.jumps.loops.clone(),
                    call: Some(exit_id),
                };
                path.calls.insert(def_id);
                path.positional = positional.clone();
                for token in prefix {
                    assign_word(&mut path, token, home);
                }
                let body = ctx.defs[def_id].body.clone();
                let def_script = ctx.defs[def_id].script_id;
                node_events(&body, def_script, &mut path, ctx, events.as_deref_mut());
                ctx.exits[exit_id].join_into(&mut path, &["returns"]);
                let saved: Vec<(String, BindingVal)> = ctx.exits[exit_id]
                    .saved
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (local, saved_val) in saved {
                    let cur = path.held(&local);
                    path.bindings.insert(local, join_values(&saved_val, &cur));
                }
                path.jumps = state.jumps.clone();
                path.calls = state.calls.clone();
                path.positional = state.positional.clone();
            }
            None => {}
        }
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

fn builtin_options(
    literal: &[String],
    value_letters: &str,
) -> (HashMap<char, Vec<String>>, Vec<String>) {
    let mut values: HashMap<char, Vec<String>> = HashMap::new();
    let mut pos = 1usize;
    while pos < literal.len() {
        let word = &literal[pos];
        if word == "--" {
            pos += 1;
            break;
        }
        if word.len() < 2 || !word.starts_with('-') {
            break;
        }
        let chars: Vec<(usize, char)> = word.char_indices().collect();
        for &(byte_idx, letter) in &chars[1..] {
            if value_letters.contains(letter) {
                let mut val = word[byte_idx + letter.len_utf8()..].to_owned();
                if val.is_empty() && pos + 1 < literal.len() {
                    pos += 1;
                    val = literal[pos].clone();
                }
                values.entry(letter).or_default().push(val);
                break;
            }
        }
        pos += 1;
    }
    (values, literal[pos..].to_vec())
}

fn program_delete_events(
    literal: &[String],
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    if literal.is_empty() {
        return;
    }
    let head = posix_basename(&literal[0]);
    match head {
        "cd" => {
            change_directory(state, &directory_operands(literal, raw), home);
            return;
        }
        "pushd" => {
            let operands = directory_operands(literal, raw);
            if operands.len() == 1
                && !pushd_stack_arg_re().is_match(&literal_command_word(&operands[0]))
            {
                change_directory(state, &operands, home);
            } else {
                popd_effect(state);
            }
            return;
        }
        "popd" => {
            popd_effect(state);
            return;
        }
        "eval" => {
            eval_events(raw, state, home, ctx, events);
            return;
        }
        "source" | "." => {
            let keys: Vec<String> = state.bindings.keys().cloned().collect();
            may_change(state, &keys);
            return;
        }
        "unset" => {
            let functions = literal[1..].iter().any(|w| w == "-f");
            for name in &literal[1..] {
                if !shell_identifier_full_re().is_match(name) {
                    continue;
                }
                if functions {
                    state.functions.remove(name);
                } else {
                    state.bindings.insert(
                        name.clone(),
                        BindingVal::Values(vec![ValueItem::Literal(String::new())]),
                    );
                }
            }
            return;
        }
        "read" => {
            let (vals, mut operands) = builtin_options(literal, "adinNptu");
            if let Some(a_vals) = vals.get(&'a') {
                operands.extend(a_vals.iter().cloned());
            }
            if operands.is_empty() {
                operands.push("REPLY".into());
            }
            set_dynamic(state, &operands);
            return;
        }
        "getopts" => {
            let mut names: Vec<String> = literal.get(2).into_iter().cloned().collect();
            names.push("OPTARG".into());
            names.push("OPTIND".into());
            set_dynamic(state, &names);
            return;
        }
        "printf" => {
            let (vals, _) = builtin_options(literal, "v");
            if let Some(v_vals) = vals.get(&'v') {
                set_dynamic(state, v_vals);
            }
            return;
        }
        "mapfile" | "readarray" => {
            let (_, operands) = builtin_options(literal, "dnOsuCc");
            let names = if let Some(first) = operands.first() {
                vec![first.clone()]
            } else {
                vec!["MAPFILE".into()]
            };
            set_dynamic(state, &names);
            return;
        }
        "let" => {
            let names: Vec<String> = literal[1..]
                .iter()
                .flat_map(|w| {
                    shell_identifier_re()
                        .find_iter(w)
                        .map(|m| m.as_str().to_owned())
                })
                .collect();
            may_change(state, &names);
            return;
        }
        "set" => {
            set_effect(literal, raw, state, home);
            return;
        }
        "shift" => {
            let count_str = literal.get(1).map(String::as_str).unwrap_or("1");
            let count = if !count_str.is_empty() && count_str.chars().all(|c| c.is_ascii_digit()) {
                count_str.parse::<usize>().ok()
            } else {
                None
            };
            shift_positional(state, count);
            return;
        }
        "trap" => {
            trap_effect(raw, state, home, ctx, events);
            return;
        }
        "alias" => {
            alias_effect(raw, state, home, events);
            return;
        }
        _ => {}
    }

    if !DELETE_COMMANDS.contains(&head) {
        return;
    }
    let is_rmdir = head == "rmdir";
    let mut end_of_options = false;
    for (lit_word, raw_word) in literal[1..].iter().zip(raw[1..].iter()) {
        if !end_of_options {
            if lit_word == "--" {
                end_of_options = true;
                continue;
            }
            if lit_word.starts_with('-') {
                continue;
            }
        }
        if let Some(ev) = events.as_deref_mut() {
            if is_rmdir {
                ev.push(DeleteEvent::EmptyDirectory(
                    raw_word.clone(),
                    state.branch(),
                ));
            } else {
                ev.push(DeleteEvent::Operand(raw_word.clone(), state.branch()));
            }
        }
    }
}

fn popd_effect(state: &mut DeleteGuardState) {
    state.cwd_lost = true;
    let cwd_val = if state.cwds.is_empty() {
        BindingVal::Dynamic
    } else {
        BindingVal::Values(state.cwds.iter().cloned().map(ValueItem::Literal).collect())
    };
    let next_oldpwd = join_values(&state.held("OLDPWD"), &cwd_val);
    state.bindings.insert("OLDPWD".into(), next_oldpwd);
    if state.bindings.contains_key("PWD") {
        state.bindings.insert("PWD".into(), BindingVal::Dynamic);
    }
}

fn eval_events(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    let texts = match script_texts(&raw[1..], state, home, false) {
        Ok(t) => t,
        Err(ExpandErr::Deferred) => return,
        Err(_) => None,
    };
    let Some(texts) = texts else {
        let text = raw[1..].join(" ");
        if could_run_delete(&text) {
            if let Some(ev) = events.as_deref_mut() {
                ev.push(DeleteEvent::Opaque(text, 0));
            }
        }
        return;
    };
    let mut outcomes = Vec::new();
    for text in texts {
        let mut path = state.branch();
        delete_text_events(&text, &mut path, ctx, events.as_deref_mut());
        outcomes.push(path);
    }
    if !outcomes.is_empty() {
        state.assign(joined_states(outcomes));
    }
}

fn set_effect(literal: &[String], raw: &[String], state: &mut DeleteGuardState, home: &str) {
    let mut pos = 1usize;
    while pos < literal.len() {
        let word = literal[pos].as_str();
        if matches!(word, "--" | "-") {
            state.positional = positional_from(&raw[pos + 1..], state, home);
            return;
        }
        if matches!(word, "-o" | "+o") {
            if literal.get(pos + 1).map(String::as_str) == Some("allexport") {
                state.allexport = if word == "-o" {
                    Allexport::On
                } else {
                    Allexport::Off
                };
            }
            pos += 2;
            continue;
        }
        if word.len() > 1 && matches!(word.as_bytes()[0], b'-' | b'+') {
            if word[1..].contains('a') {
                state.allexport = if word.starts_with('-') {
                    Allexport::On
                } else {
                    Allexport::Off
                };
            }
            pos += 1;
            continue;
        }
        state.positional = positional_from(&raw[pos..], state, home);
        return;
    }
}

fn trap_effect(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    ctx: &mut EvalContext,
    events: Option<&mut Vec<DeleteEvent>>,
) {
    let Some(action) = trap_action(raw) else {
        return;
    };
    let texts = match shell_string_script(&action) {
        None => None,
        Some((script, true)) => Some(vec![script]),
        Some((_, false)) => match script_texts(std::slice::from_ref(&action), state, home, false) {
            Ok(t) => t,
            Err(ExpandErr::Deferred) => return,
            Err(_) => None,
        },
    };
    let Some(texts) = texts else {
        if could_run_delete(&action) {
            if let Some(ev) = events {
                ev.push(DeleteEvent::Opaque(action, 0));
            }
        }
        return;
    };
    for text in texts {
        if !text.trim().is_empty() {
            let trap_id = ctx.intern_trap(&text);
            ctx.traps[trap_id].observe(state);
            if !state.traps.contains(&trap_id) {
                state.traps.push(trap_id);
            }
        }
    }
}

fn alias_effect(
    raw: &[String],
    state: &mut DeleteGuardState,
    home: &str,
    mut events: Option<&mut Vec<DeleteEvent>>,
) {
    for word in &raw[1..] {
        let texts = match script_texts(std::slice::from_ref(word), state, home, false) {
            Ok(t) => t,
            Err(ExpandErr::Deferred) => continue,
            Err(_) => None,
        };
        let Some(texts) = texts else {
            if could_run_delete(word) {
                if let Some(ev) = events.as_deref_mut() {
                    ev.push(DeleteEvent::Opaque(word.clone(), 0));
                }
            }
            continue;
        };
        for text in texts {
            if let Some((name, val)) = text.split_once('=') {
                if alias_name_full_re().is_match(name) {
                    let entry = state.aliases.entry(name.to_owned()).or_default();
                    let v = val.to_owned();
                    if !entry.contains(&v) {
                        entry.push(v);
                    }
                }
            }
        }
    }
}

// ── DeleteJudge, public entry points ────────────────────────────────────

fn repository_metadata_anchors(cwd: Option<&str>, home: &str) -> Vec<String> {
    let Some(cwd_str) = cwd.filter(|c| !c.is_empty()) else {
        return Vec::new();
    };
    let home_opt = (!home.is_empty()).then_some(home);
    let Ok(chain) = checkout_chain(cwd_str, home_opt) else {
        return Vec::new();
    };
    let mut anchors = Vec::new();
    for (root, common, git_dir) in chain {
        for raw_path in [posix_join(&root, ".git"), git_dir, common] {
            let p = posix_normpath(&raw_path);
            if !anchors.contains(&p) {
                anchors.push(p);
            }
        }
    }
    anchors
}

fn names_something(path: &str) -> bool {
    if has_glob(path) {
        !posix_glob(path).is_empty()
    } else {
        lexists(path)
    }
}

fn empty_names(raw_operand: &str, state: &DeleteGuardState) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for caps in referenced_name_re().captures_iter(raw_operand) {
        let name = caps.get(1).expect("name").as_str();
        if !seen.insert(name.to_owned()) {
            continue;
        }
        if matches!(name, "PWD" | "HOME") {
            continue;
        }
        if let BindingVal::Values(vals) = state.held(name) {
            if vals
                .iter()
                .any(|v| matches!(v, ValueItem::Literal(s) if s.is_empty()))
            {
                names.push(format!("${name}"));
            }
        }
    }
    names
}

struct DeleteJudge {
    home: String,
    cwd: Option<String>,
    ws_real: Option<String>,
    min_delete_depth: usize,
    protected: Vec<(&'static str, String)>,
    repository: Option<Vec<String>>,
}

impl DeleteJudge {
    fn new(
        cwd: Option<&str>,
        ws_real: Option<String>,
        home: String,
        min_delete_depth: usize,
    ) -> Self {
        let norm_cwd = cwd
            .filter(|c| !c.is_empty() && c.starts_with('/'))
            .map(posix_normpath);
        let mut protected = Vec::new();
        if !home.is_empty() && home.starts_with('/') {
            protected.push(("home", posix_normpath(&home)));
        }
        if let Some(ref c) = norm_cwd {
            protected.push(("workspace", c.clone()));
        }
        Self {
            home,
            cwd: norm_cwd,
            ws_real,
            min_delete_depth: min_delete_depth.max(1),
            protected,
            repository: None,
        }
    }

    fn repository_anchors(&mut self) -> &[String] {
        if self.repository.is_none() {
            self.repository = Some(repository_metadata_anchors(self.cwd.as_deref(), &self.home));
        }
        self.repository.as_deref().unwrap_or(&[])
    }

    fn anchor_reason(&mut self, normalized: &str) -> Option<(String, String)> {
        let prefix_with_slash = if normalized == "/" {
            "/".to_owned()
        } else {
            format!("{normalized}/")
        };
        for (label, anchor) in &self.protected {
            if normalized == anchor || anchor.starts_with(&prefix_with_slash) {
                return Some((
                    (*label).to_owned(),
                    format!("target is the {label} directory ({normalized}) itself or an ancestor of it"),
                ));
            }
        }
        if let Some(ref cwd) = self.cwd {
            let cwd_prefix = format!("{}/", cwd.trim_end_matches('/'));
            if normalized.starts_with(&cwd_prefix)
                && !normalized.split('/').any(|seg| seg == ".git")
            {
                return None;
            }
        }
        if has_glob(normalized) || !lexists(normalized) {
            return None;
        }
        let repo_anchors = self.repository_anchors().to_vec();
        if !repo_anchors.is_empty() {
            let real = posix_realpath(normalized);
            for anchor in &repo_anchors {
                for target in [normalized, real.as_str()] {
                    let t_prefix = format!("{}/", target.trim_end_matches('/'));
                    if target == anchor || anchor.starts_with(&t_prefix) {
                        return Some((
                            "repository".into(),
                            format!(
                                "target {normalized} is the Git metadata ({anchor}) of the checkout holding the working directory or an ancestor of it"
                            ),
                        ));
                    }
                }
            }
        }
        None
    }

    fn judge(
        &mut self,
        raw_operand: &str,
        state: &DeleteGuardState,
    ) -> Option<(String, String, String)> {
        let expanded = match expand_delete_operand(raw_operand, state, &self.home) {
            Ok(Some(e)) => e,
            Ok(None) | Err(ExpandErr::Deferred) => return None,
            Err(_) => return None,
        };
        for (candidate, unproven_names) in expanded.candidates.iter().zip(expanded.collapsed.iter())
        {
            if !unproven_names.is_empty() {
                continue;
            }
            let (text, glob_marked) = match candidate.strip_suffix(GLOB_MARK) {
                Some(stripped) => (stripped, true),
                None => (candidate.as_str(), false),
            };
            if text.is_empty() {
                continue;
            }
            if !text.starts_with('/') && (state.cwd_lost || state.cwds.is_empty()) {
                continue;
            }
            let marker = if glob_marked { GLOB_MARK } else { "" };
            let paths: Vec<String> = if text.starts_with('/') {
                vec![format!("{text}{marker}")]
            } else {
                state
                    .cwds
                    .iter()
                    .map(|base| format!("{}{marker}", posix_join(base, text)))
                    .collect()
            };
            for path in paths {
                let (normalized, depth) = candidate_depth(&path);
                let mut verdict_reason: Option<(String, String)> = None;
                if depth < self.min_delete_depth
                    && (state.elsewhere || names_something(&normalized))
                {
                    verdict_reason = Some((
                        "shallow".into(),
                        format!(
                            "resolves to {normalized} (<{} path components)",
                            self.min_delete_depth
                        ),
                    ));
                }
                if verdict_reason.is_none() {
                    verdict_reason = self.anchor_reason(&normalized);
                }
                if verdict_reason.is_none() {
                    if let Some(ref ws_real) = self.ws_real {
                        let tgt_real = posix_realpath(&normalized);
                        let ws_prefix = if ws_real == "/" {
                            "/".to_owned()
                        } else {
                            format!("{ws_real}/")
                        };
                        if tgt_real != *ws_real && !tgt_real.starts_with(&ws_prefix) {
                            verdict_reason = Some((
                                "containment".into(),
                                "target resolves outside the workspace".into(),
                            ));
                        }
                    }
                }
                if let Some((reason, mut detail)) = verdict_reason {
                    let empty = empty_names(raw_operand, state);
                    if !empty.is_empty() && matches!(reason.as_str(), "shallow" | "home") {
                        detail.push_str(&format!(" when {} is empty", empty.join(", ")));
                    }
                    return Some((raw_operand.to_owned(), reason, detail));
                }
            }
        }
        None
    }
}

fn unparsed_excerpt(text: &str, offset: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let clamped = offset.min(chars.len());
    let start = clamped.saturating_sub(20);
    let end = (start + 40).min(chars.len());
    chars[start..end].iter().collect()
}

pub fn catastrophic_delete_detail(
    command: &str,
    cwd: Option<&str>,
    environment: Option<HashMap<String, String>>,
    home: &str,
    min_delete_depth: usize,
    ws_real: Option<String>,
) -> Option<(String, String, String)> {
    if command.is_empty() || !could_run_delete(command) {
        return None;
    }
    let mut ctx = EvalContext::new();
    let Ok(root_script) = ctx.parse_script(command) else {
        return None;
    };
    let mut judge = DeleteJudge::new(cwd, ws_real, home.to_owned(), min_delete_depth);
    let mut state = DeleteGuardState::new(cwd, environment.map(Rc::new), home.to_owned());
    for event in command_events(root_script, &mut state, &mut ctx) {
        if let DeleteEvent::Operand(payload, ev_state) = event {
            if let Some(verdict) = judge.judge(&payload, &ev_state) {
                return Some(verdict);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedDeleteTarget {
    pub operand: String,
    pub candidates: Option<Vec<String>>,
    pub unproven: Vec<String>,
}

pub fn resolve_delete_targets(
    command: &str,
    cwd: Option<&str>,
    environment: Option<HashMap<String, String>>,
    home: &str,
) -> Vec<ResolvedDeleteTarget> {
    if command.trim().is_empty() {
        return Vec::new();
    }
    let mut ctx = EvalContext::new();
    let root_script = match ctx.parse_script(command) {
        Ok(id) => id,
        Err((_, offset)) => {
            if !could_run_delete(command) {
                return Vec::new();
            }
            return vec![ResolvedDeleteTarget {
                operand: unparsed_excerpt(command, offset),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            }];
        }
    };
    let mut state = DeleteGuardState::new(cwd, environment.map(Rc::new), home.to_owned());
    let mut resolved_targets = Vec::new();
    for event in command_events(root_script, &mut state, &mut ctx) {
        match event {
            DeleteEvent::Operand(payload, ev_state)
            | DeleteEvent::EmptyDirectory(payload, ev_state) => {
                resolved_targets.push(resolved_target(&payload, &ev_state, home));
            }
            DeleteEvent::Opaque(payload, offset) => {
                resolved_targets.push(ResolvedDeleteTarget {
                    operand: unparsed_excerpt(&payload, offset),
                    candidates: None,
                    unproven: vec!["<opaque>".into()],
                });
            }
            DeleteEvent::Recursion(name) => {
                if could_run_delete(command) {
                    resolved_targets.push(ResolvedDeleteTarget {
                        operand: name,
                        candidates: None,
                        unproven: vec!["<opaque>".into()],
                    });
                }
            }
        }
    }
    resolved_targets
}

fn resolved_target(operand: &str, state: &DeleteGuardState, home: &str) -> ResolvedDeleteTarget {
    let expanded = match expand_delete_operand(operand, state, home) {
        Ok(Some(e)) => e,
        Ok(None) | Err(_) => {
            return ResolvedDeleteTarget {
                operand: operand.to_owned(),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            };
        }
    };
    let mut paths = Vec::new();
    for candidate in &expanded.candidates {
        let text = candidate.strip_suffix(GLOB_MARK).unwrap_or(candidate);
        if text.is_empty() {
            continue;
        }
        if text.starts_with('/') {
            paths.push(posix_normpath(text));
        } else if state.cwd_lost {
            return ResolvedDeleteTarget {
                operand: operand.to_owned(),
                candidates: None,
                unproven: vec!["<opaque>".into()],
            };
        } else {
            for base in &state.cwds {
                paths.push(posix_normpath(&posix_join(base, text)));
            }
        }
    }
    ResolvedDeleteTarget {
        operand: operand.to_owned(),
        candidates: Some(paths),
        unproven: expanded.unproven.into_iter().collect(),
    }
}

fn python_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn delete_refusal_message(target: &str, reason: &str, why: &str) -> String {
    let lead = match reason {
        "shallow" => "refusing to delete top-level path",
        "home" => "refusing to delete the home directory",
        "workspace" => "refusing to delete the workspace directory",
        "repository" => "refusing to delete the repository metadata",
        "containment" => "refusing to delete outside the workspace",
        _ => "refusing to delete",
    };
    format!(
        "Command blocked for safety: {lead} {} — {why}.",
        python_repr_str(target)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_guard_catches_shallow_and_unset_collapse_and_allows_safe_deep() {
        let env: HashMap<String, String> = HashMap::new();
        let v1 = catastrophic_delete_detail(
            "rm -rf /",
            Some("/tmp/ws/sub"),
            Some(env.clone()),
            "/home/test",
            2,
            None,
        );
        assert!(v1.is_some());
        assert_eq!(v1.as_ref().unwrap().1, "shallow");

        let v2 = catastrophic_delete_detail(
            "rm -rf \"$UNSET/\"",
            Some("/tmp/ws/sub"),
            Some(env.clone()),
            "/home/test",
            2,
            None,
        );
        assert!(v2.is_some());
        assert!(v2.as_ref().unwrap().2.contains("$UNSET"));

        let v3 = catastrophic_delete_detail(
            "D=/tmp/a/b; rm -rf \"$D\"",
            Some("/tmp/ws/sub"),
            Some(env.clone()),
            "/home/test",
            2,
            None,
        );
        assert!(v3.is_none());

        let v4 = catastrophic_delete_detail(
            "echo 'rm -rf /'",
            Some("/tmp/ws/sub"),
            Some(env),
            "/home/test",
            2,
            None,
        );
        assert!(v4.is_none());
    }

    #[test]
    fn could_run_delete_enforces_word_boundaries() {
        assert!(!could_run_delete(""));
        assert!(!could_run_delete("echo format platform arm"));
        assert!(!could_run_delete("cat my-rm rm.txt unlink_file arm64"));
        assert!(could_run_delete("rm -rf /tmp/a"));
        assert!(could_run_delete("/bin/rm foo"));
        assert!(could_run_delete("rmdir /tmp/empty"));
        assert!(could_run_delete("unlink /tmp/file"));
        assert!(could_run_delete("echo hi;rm a"));
    }

    #[test]
    fn delete_guard_blocks_shallow_home_workspace_glob_unset_and_control_flow() {
        let env: HashMap<String, String> = HashMap::new();
        let judge = |cmd: &str| {
            catastrophic_delete_detail(
                cmd,
                Some("/tmp/ws/sub"),
                Some(env.clone()),
                "/home/test",
                2,
                None,
            )
        };

        // Shallow & root & glob collapse
        for cmd in [
            "rm -rf /",
            "rm -rf /etc",
            "rm -rf /*",
            "rm -rf /tmp/*",
            "rm -rf /tmp/..",
            "unlink /etc",
            "cd / && rm -rf etc",
            "D=/; rm -rf \"$D\"",
            "D=/tmp/a/b; unset D; rm -rf \"$D/\"",
            "for p in /tmp/a/b /etc; do rm -rf \"$p\"; done",
            "if false; then rm -rf /tmp/a/b; else rm -rf /etc; fi",
            "case x in x) rm -rf /etc;; esac",
            "nuke() { rm -rf \"$1\"; }; nuke /etc",
            "alias nuke='rm -rf'; nuke /etc",
            "eval 'rm -rf /etc'",
            "sudo rm -rf /etc",
            "env FOO=1 rm -rf /etc",
            "sh -c 'rm -rf /etc'",
            "bash <<'EOF'\nrm -rf /etc\nEOF",
            "echo 'rm -rf /etc' | sh",
            "xargs -0 rm -rf /etc",
            "find /tmp/ws/sub -exec rm -rf /etc +",
            "setsid rm -rf /etc",
        ] {
            let verdict = judge(cmd).unwrap_or_else(|| panic!("must block {cmd:?}"));
            assert_eq!(
                verdict.1, "shallow",
                "wrong reason for {cmd:?}: {verdict:?}"
            );
        }

        // Unset variable collapse names the offending variable
        let unset_brace = judge("rm -rf \"${EMPTY_DIR}/\"").expect("must block unset var");
        assert_eq!(unset_brace.1, "shallow");
        assert!(
            unset_brace.2.contains("$EMPTY_DIR"),
            "missing var name in {:?}",
            unset_brace.2
        );

        // Home directory protection
        for cmd in [
            "rm -rf ~",
            "rm -rf ~/",
            "rm -rf \"$HOME\"",
            "rm -rf /home/test",
        ] {
            let verdict = judge(cmd).unwrap_or_else(|| panic!("must block home {cmd:?}"));
            assert_eq!(verdict.1, "home", "wrong reason for {cmd:?}: {verdict:?}");
        }

        // Workspace directory itself and parent
        for cmd in ["rm -rf .", "rm -rf ./", "rm -rf /tmp/ws/sub", "rm -rf .."] {
            let verdict = judge(cmd).unwrap_or_else(|| panic!("must block workspace {cmd:?}"));
            assert_eq!(
                verdict.1, "workspace",
                "wrong reason for {cmd:?}: {verdict:?}"
            );
        }

        // Zero false positives on safe deep paths, quoted strings, and data heredocs
        for safe in [
            "rm -rf /tmp/ws/sub/target/debug",
            "rm -f build/output.o",
            "echo \"rm -rf /\"",
            "grep -n 'rm -rf /etc' README.md",
            "cat <<'EOF'\nrm -rf /\nunlink /etc/passwd\nEOF",
            "printf '%s\n' 'rm -rf ~'",
            "git status",
        ] {
            let verdict = judge(safe);
            assert!(verdict.is_none(), "false positive on {safe:?}: {verdict:?}");
        }
    }

    #[test]
    fn delete_guard_enforces_workspace_containment_symlink_escape_and_git_metadata() {
        let dir = crate::tempdir_guard::TempDirGuard::new("delete-guard-").unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ws = base.join("workspace");
        let outside = base.join("outside_victim");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(ws.join("sub/cache")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let escape_link = ws.join("sub/escape");
        std::os::unix::fs::symlink(&outside, &escape_link).unwrap();

        let ws_str = ws.to_string_lossy().into_owned();
        let outside_str = outside.to_string_lossy().into_owned();
        let env: HashMap<String, String> = HashMap::new();

        // Safe deep delete inside workspace is allowed
        let ok = catastrophic_delete_detail(
            "rm -rf sub/cache",
            Some(&ws_str),
            Some(env.clone()),
            "/home/test",
            2,
            Some(ws_str.clone()),
        );
        assert!(
            ok.is_none(),
            "in-workspace deep subdir must be allowed: {ok:?}"
        );

        // Direct outside-workspace path is blocked by containment
        let out = catastrophic_delete_detail(
            &format!("rm -rf '{outside_str}'"),
            Some(&ws_str),
            Some(env.clone()),
            "/home/test",
            2,
            Some(ws_str.clone()),
        )
        .expect("outside workspace path must be blocked");
        assert_eq!(out.1, "containment", "{out:?}");

        // Symlink inside workspace pointing outside is blocked by containment
        let sym = catastrophic_delete_detail(
            "rm -rf sub/escape",
            Some(&ws_str),
            Some(env.clone()),
            "/home/test",
            2,
            Some(ws_str.clone()),
        )
        .expect("symlink escaping workspace must be blocked");
        assert_eq!(sym.1, "containment", "{sym:?}");

        // Repository .git metadata protection
        let repo = catastrophic_delete_detail(
            "rm -rf .git",
            Some(&ws_str),
            Some(env),
            "/home/test",
            2,
            Some(ws_str.clone()),
        )
        .expect(".git metadata deletion must be blocked");
        assert_eq!(repo.1, "repository", "{repo:?}");
    }

    #[test]
    fn resolve_delete_targets_and_refusal_message_cover_all_shapes() {
        let env: HashMap<String, String> = HashMap::new();
        assert!(
            resolve_delete_targets("   ", Some("/tmp/ws"), Some(env.clone()), "/home/u").is_empty()
        );
        assert!(
            resolve_delete_targets("echo hi", Some("/tmp/ws"), Some(env.clone()), "/home/u")
                .is_empty()
        );

        let rm_targets = resolve_delete_targets(
            "rm -rf -- a/b /tmp/x/y && rmdir empty_dir",
            Some("/tmp/ws"),
            Some(env.clone()),
            "/home/u",
        );
        assert_eq!(rm_targets.len(), 3);
        assert_eq!(
            rm_targets[0].candidates.as_deref(),
            Some(&["/tmp/ws/a/b".to_owned()][..])
        );
        assert!(rm_targets[0].unproven.is_empty());
        assert_eq!(
            rm_targets[1].candidates.as_deref(),
            Some(&["/tmp/x/y".to_owned()][..])
        );
        assert_eq!(
            rm_targets[2].candidates.as_deref(),
            Some(&["/tmp/ws/empty_dir".to_owned()][..])
        );

        // Unparseable shell with rm emits opaque target rather than silently returning empty
        let opaque = resolve_delete_targets(
            "rm -rf 'unterminated",
            Some("/tmp/ws"),
            Some(env),
            "/home/u",
        );
        assert_eq!(opaque.len(), 1);
        assert!(opaque[0].candidates.is_none());
        assert_eq!(opaque[0].unproven, vec!["<opaque>"]);

        // Refusal message formatting for all reasons and special character quoting
        assert!(delete_refusal_message("/", "shallow", "too shallow")
            .contains("refusing to delete top-level path '/'"));
        assert!(delete_refusal_message("~", "home", "home dir")
            .contains("refusing to delete the home directory '~'"));
        assert!(delete_refusal_message(".", "workspace", "ws")
            .contains("refusing to delete the workspace directory '.'"));
        assert!(delete_refusal_message(".git", "repository", "repo")
            .contains("refusing to delete the repository metadata '.git'"));
        assert!(delete_refusal_message("/etc/a", "containment", "outside")
            .contains("refusing to delete outside the workspace '/etc/a'"));
        let quoted = delete_refusal_message("a'b\n\x00", "other", "custom");
        assert!(quoted.contains("\"a'b\\n\\x00\""), "{quoted}");
    }
}
