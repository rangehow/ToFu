use regex::Regex;
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

pub(super) const DELETE_BINDING_CAP: usize = 8;
pub(super) const CWD_CAP: usize = 8;
pub(super) const GLOB_MARK: &str = "\x00glob";
pub(super) const DEFAULT_IFS: &str = " \t\n";

pub(super) const DELETE_COMMANDS: &[&str] = &["rm", "rmdir", "unlink"];
pub(super) const DECLARATION_BUILTINS: &[&str] =
    &["export", "readonly", "declare", "typeset", "local"];
pub(super) const SPECIAL_BUILTINS: &[&str] = &[
    ":", ".", "break", "continue", "eval", "exec", "exit", "export", "readonly", "return", "set",
    "shift", "times", "trap", "unset",
];
pub(super) const FOREIGN_FILESYSTEM_RUNNERS: &[&str] = &[
    "ssh", "chroot", "nsenter", "unshare", "docker", "podman", "kubectl",
];
pub(super) const SHELL_CALLED_FUNCTIONS: &[&str] =
    &["command_not_found_handle", "command_not_found_handler"];
pub(super) const UNPAIRED_SYNTAX: &[&str] = &[
    "{", "}", "!", "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "time",
];

// Longest first, so `:-` wins over `:`, `##` over `#`, `//` over `/`.
pub(super) const PARAMETER_OPERATORS: &[&str] = &[
    ":-", ":=", ":?", ":+", "-", "=", "?", "+", "##", "#", "%%", "%", "//", "/#", "/%", "/", "^^",
    "^", ",,", ",", "@", ":",
];

pub(super) fn assignment_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A([A-Za-z_][A-Za-z0-9_]*)(\+?)=").expect("assignment_word_re"))
}

pub(super) fn shell_identifier_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("shell_identifier_re"))
}

pub(super) fn shell_identifier_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").expect("shell_identifier_full_re"))
}

pub(super) fn referenced_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)").expect("referenced_name_re"))
}

pub(super) fn parameter_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*#?$!0-])").expect("parameter_name_re")
    })
}

pub(super) fn default_assignment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*):?=").expect("default_assignment_re")
    })
}

pub(super) fn output_redirect_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:([0-9]+)|&)?(?:>>?|>\||<>|>&)\z").expect("output_redirect_re")
    })
}

pub(super) fn brace_sequence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\A(?:(-?[0-9]+)\.\.(-?[0-9]+)(?:\.\.(-?[0-9]+))?|([A-Za-z])\.\.([A-Za-z])(?:\.\.(-?[0-9]+))?)\z",
        )
        .expect("brace_sequence_re")
    })
}

pub(super) fn echo_flag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A-[neE]+\z").expect("echo_flag_re"))
}

pub(super) fn pushd_stack_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[+-][0-9]+\z").expect("pushd_stack_arg_re"))
}

pub(super) fn alias_name_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\A[^\s'"\\$`=<>|&;()]+\z"#).expect("alias_name_full_re"))
}

pub(super) fn substitution_untracked_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<<|(?:^|\s)#").expect("sub_untracked"))
}

pub(super) fn has_untracked_substitution(body: &str) -> bool {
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

pub(super) fn substitution_end_body(source: &str, start: usize) -> Option<usize> {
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

pub(super) fn arithmetic_end(source: &str, start: usize) -> Option<usize> {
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

pub(super) fn parameter_end(raw: &str, start: usize) -> Option<usize> {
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
pub(super) enum ValueItem {
    Literal(String),
    Collapsed {
        text: String,
        names: BTreeSet<String>,
    },
    Dynamic,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BindingVal {
    Dynamic,
    Deferred,
    Overflow,
    Values(Vec<ValueItem>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ComparableVal {
    Dynamic,
    Deferred,
    Overflow,
    Set(BTreeSet<ValueItem>),
}

impl BindingVal {
    pub(super) fn comparable(&self) -> ComparableVal {
        match self {
            BindingVal::Dynamic => ComparableVal::Dynamic,
            BindingVal::Deferred => ComparableVal::Deferred,
            BindingVal::Overflow => ComparableVal::Overflow,
            BindingVal::Values(v) => ComparableVal::Set(v.iter().cloned().collect()),
        }
    }

    pub(super) fn is_empty_tuple(&self) -> bool {
        matches!(self, BindingVal::Values(v) if v.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExpandErr {
    Deferred,
    Unenumerable,
    Overflowed,
}

pub(super) fn dedupe_values(items: impl IntoIterator<Item = ValueItem>) -> Vec<ValueItem> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub(super) fn dedupe_strings(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub(super) fn value_set(values: Vec<ValueItem>) -> BindingVal {
    if values.len() == 1 && values[0] == ValueItem::Dynamic {
        return BindingVal::Dynamic;
    }
    if values.len() > DELETE_BINDING_CAP {
        return BindingVal::Overflow;
    }
    BindingVal::Values(values)
}

pub(super) fn value_tuple(val: &BindingVal) -> Result<Vec<ValueItem>, ExpandErr> {
    match val {
        BindingVal::Deferred => Err(ExpandErr::Deferred),
        BindingVal::Dynamic | BindingVal::Overflow => Ok(vec![ValueItem::Dynamic]),
        BindingVal::Values(v) => Ok(v.clone()),
    }
}

pub(super) fn join_values(mine: &BindingVal, theirs: &BindingVal) -> BindingVal {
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

pub(super) fn may_be_empty(value: &ValueItem) -> bool {
    matches!(value, ValueItem::Dynamic) || matches!(value, ValueItem::Literal(s) if s.is_empty())
}

pub(super) fn has_glob(text: &str) -> bool {
    text.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

pub(super) fn brief(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(40).collect()
}

pub(super) fn field_value(
    text: &str,
    names: &BTreeSet<String>,
    glob: bool,
    trusted: bool,
) -> ValueItem {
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

pub(super) fn split_value(value: &ValueItem) -> Option<(String, BTreeSet<String>, bool)> {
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

pub(super) fn text_of(value: &ValueItem) -> String {
    match value {
        ValueItem::Literal(s) => s.strip_suffix(GLOB_MARK).unwrap_or(s).to_owned(),
        ValueItem::Collapsed { text, .. } => {
            text.strip_suffix(GLOB_MARK).unwrap_or(text).to_owned()
        }
        ValueItem::Dynamic | ValueItem::Trusted => String::new(),
    }
}
