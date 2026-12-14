//! Pure, bounded shell structure parser, control-flow grouper, and command-text
//! rewrite region extractor.
//!
//! Pure-Rust port of `packages/tofu-project/src`.
//! All offsets and ranges are Unicode scalar (Python `str` character) indices.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::error::{ProjectError, ProjectResult};

const MAX_DEPTH: usize = 32;

const LEADING_RESERVED: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "time",
    "function",
];

const CONTROL_WORDS: &[&str] = &[
    "{", "}", "!", "if", "then", "elif", "else", "fi", "while", "until", "do", "done",
];

const CLOSING_WORDS: &[&str] = &["}", "fi", "done"];

const TIMED_WORDS: &[&str] = &[
    "{", "}", "!", "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "for",
    "select", "case", "function",
];

fn is_word_end(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Heredoc {
    pub delimiter: String,
    pub quoted: bool,
    pub strip_tabs: bool,
    pub body: String,
    pub nested: Vec<Vec<ShellItem>>,
    pub offset: usize,
    pub body_start: Option<usize>,
    pub end: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ShellItem {
    SimpleCommand {
        words: Vec<String>,
        redirects: Vec<(String, String)>,
        separator: String,
        nested: Vec<Vec<ShellItem>>,
        heredocs: Vec<Heredoc>,
    },
    Subshell {
        body: Vec<ShellItem>,
        separator: String,
        redirects: Vec<(String, String)>,
        nested: Vec<Vec<ShellItem>>,
        heredocs: Vec<Heredoc>,
    },
    CaseClause {
        patterns: Vec<String>,
        words: Vec<String>,
        redirects: Vec<(String, String)>,
        separator: String,
        nested: Vec<Vec<ShellItem>>,
        heredocs: Vec<Heredoc>,
    },
    CaseEnd {
        words: Vec<String>,
        redirects: Vec<(String, String)>,
        separator: String,
        nested: Vec<Vec<ShellItem>>,
        heredocs: Vec<Heredoc>,
    },
}

impl ShellItem {
    pub fn nested(&self) -> &[Vec<ShellItem>] {
        match self {
            Self::SimpleCommand { nested, .. }
            | Self::Subshell { nested, .. }
            | Self::CaseClause { nested, .. }
            | Self::CaseEnd { nested, .. } => nested,
        }
    }

    pub fn redirects(&self) -> &[(String, String)] {
        match self {
            Self::SimpleCommand { redirects, .. }
            | Self::Subshell { redirects, .. }
            | Self::CaseClause { redirects, .. }
            | Self::CaseEnd { redirects, .. } => redirects,
        }
    }

    pub fn heredocs(&self) -> &[Heredoc] {
        match self {
            Self::SimpleCommand { heredocs, .. }
            | Self::Subshell { heredocs, .. }
            | Self::CaseClause { heredocs, .. }
            | Self::CaseEnd { heredocs, .. } => heredocs,
        }
    }

    pub fn separator(&self) -> &str {
        match self {
            Self::SimpleCommand { separator, .. }
            | Self::Subshell { separator, .. }
            | Self::CaseClause { separator, .. }
            | Self::CaseEnd { separator, .. } => separator,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AndOr {
    pub pipelines: Vec<(String, Pipeline)>,
    pub background: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pipeline {
    pub commands: Vec<ControlNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum ControlNode {
    ItemRun {
        index: usize,
        words: Option<Vec<String>>,
    },
    Compound {
        kind: String,
        parts: CompoundParts,
        items: Vec<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "variant")]
pub enum CompoundParts {
    Group {
        body: Vec<AndOr>,
    },
    If {
        clauses: Vec<(Vec<AndOr>, Vec<AndOr>)>,
        else_body: Option<Vec<AndOr>>,
    },
    Loop {
        condition: Vec<AndOr>,
        body: Vec<AndOr>,
    },
    For {
        header: Vec<String>,
        body: Vec<AndOr>,
    },
    Case {
        clauses: Vec<(usize, Vec<AndOr>, String)>,
    },
    Function {
        name: String,
        body: Box<ControlNode>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewriteText {
    pub view: String,
    pub ranges: Vec<(usize, usize)>,
}

pub fn parse_shell_structure(source: &str) -> ProjectResult<Vec<ShellItem>> {
    let chars: Vec<char> = source.chars().collect();
    let mut lexer = Lexer::new(&chars, 0, 0, false)?;
    lexer.script(None)
}

fn match_array_assignment(so_far: &str) -> bool {
    let chars: Vec<char> = so_far.chars().collect();
    if chars.is_empty() {
        return false;
    }
    let mut i = 0;
    if !(chars[0].is_ascii_alphabetic() || chars[0] == '_') {
        return false;
    }
    i += 1;
    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
        i += 1;
    }
    if i < chars.len() && chars[i] == '[' {
        i += 1;
        while i < chars.len() && chars[i] != ']' {
            i += 1;
        }
        if i >= chars.len() {
            return false;
        }
        i += 1;
    }
    if i < chars.len() && chars[i] == '+' {
        i += 1;
    }
    i + 1 == chars.len() && chars[i] == '='
}

/// Match `_REDIRECT` regex at `chars[start..]`; return matched length in chars.
fn match_redirect(chars: &[char], start: usize) -> Option<usize> {
    let n = chars.len();
    if start >= n {
        return None;
    }
    // Check `&>>` or `&>`
    if chars[start] == '&' && start + 1 < n && chars[start + 1] == '>' {
        return Some(if start + 2 < n && chars[start + 2] == '>' {
            3
        } else {
            2
        });
    }
    let mut i = start;
    if chars[i].is_ascii_digit() {
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
    } else if chars[i] == '{' {
        let mut j = i + 1;
        if j < n && (chars[j].is_ascii_alphabetic() || chars[j] == '_') {
            j += 1;
            while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j < n && chars[j] == '}' {
                i = j + 1;
            }
        }
    }
    if i >= n {
        return None;
    }
    // Operators in exact alternation order: <<<|<<-|<<|<>|<&|>&|>>|>\||<|>
    let rest = &chars[i..];
    let op_len = if rest.starts_with(&['<', '<', '<']) || rest.starts_with(&['<', '<', '-']) {
        3
    } else if rest.starts_with(&['<', '<'])
        || rest.starts_with(&['<', '>'])
        || rest.starts_with(&['<', '&'])
        || rest.starts_with(&['>', '&'])
        || rest.starts_with(&['>', '>'])
        || rest.starts_with(&['>', '|'])
    {
        2
    } else if matches!(rest[0], '<' | '>') {
        1
    } else {
        return None;
    };
    Some((i - start) + op_len)
}

fn heredoc_delimiter(raw: &str) -> (String, bool) {
    let quoted = raw.chars().any(|c| matches!(c, '\'' | '"' | '\\'));
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match quote {
            None => {
                if matches!(ch, '\'' | '"') {
                    quote = Some(ch);
                } else if ch == '\\' && index + 1 < chars.len() {
                    index += 1;
                    out.push(chars[index]);
                } else {
                    out.push(ch);
                }
            }
            Some(q) if ch == q => {
                quote = None;
            }
            Some('"')
                if ch == '\\'
                    && index + 1 < chars.len()
                    && matches!(chars[index + 1], '$' | '`' | '"' | '\\') =>
            {
                index += 1;
                out.push(chars[index]);
            }
            Some(_) => out.push(ch),
        }
        index += 1;
    }
    (out, quoted)
}

enum Closer {
    Paren,
    Case,
}

// Mirror Python's shared reference to Heredoc via pool indices during lexing,
// of each `script()` / `_nested_script()`!
// Wait: because heredocs opened inside a substitution close at the ENCLOSING line's
// newline (lines 992-994 of command_structure), keeping a single `heredoc_pool: Vec<Heredoc>`
// across the whole parse (or returning pool indices then patching them after lexing)
// handles cross-substitution heredocs 100% identically to Python's object references!

enum RawItem {
    SimpleCommand {
        words: Vec<String>,
        redirects: Vec<(String, String)>,
        separator: String,
        nested: Vec<Vec<RawItem>>,
        heredoc_ids: Vec<usize>,
    },
    Subshell {
        body: Vec<RawItem>,
        separator: String,
        redirects: Vec<(String, String)>,
        nested: Vec<Vec<RawItem>>,
        heredoc_ids: Vec<usize>,
    },
    CaseClause {
        patterns: Vec<String>,
        separator: String,
        nested: Vec<Vec<RawItem>>,
    },
    CaseEnd {
        redirects: Vec<(String, String)>,
        separator: String,
        nested: Vec<Vec<RawItem>>,
        heredoc_ids: Vec<usize>,
    },
}

struct SharedPool {
    heredocs: Vec<Heredoc>,
    command_ranges: Vec<(usize, usize)>,
    opaque: Vec<(usize, usize)>,
    track_coords: bool,
}

impl SharedPool {
    fn materialize(&self, items: Vec<RawItem>) -> Vec<ShellItem> {
        items
            .into_iter()
            .map(|item| match item {
                RawItem::SimpleCommand {
                    words,
                    redirects,
                    separator,
                    nested,
                    heredoc_ids,
                } => ShellItem::SimpleCommand {
                    words,
                    redirects,
                    separator,
                    nested: nested.into_iter().map(|s| self.materialize(s)).collect(),
                    heredocs: heredoc_ids
                        .into_iter()
                        .map(|id| self.heredocs[id].clone())
                        .collect(),
                },
                RawItem::Subshell {
                    body,
                    separator,
                    redirects,
                    nested,
                    heredoc_ids,
                } => ShellItem::Subshell {
                    body: self.materialize(body),
                    separator,
                    redirects,
                    nested: nested.into_iter().map(|s| self.materialize(s)).collect(),
                    heredocs: heredoc_ids
                        .into_iter()
                        .map(|id| self.heredocs[id].clone())
                        .collect(),
                },
                RawItem::CaseClause {
                    patterns,
                    separator,
                    nested,
                } => ShellItem::CaseClause {
                    patterns,
                    words: Vec::new(),
                    redirects: Vec::new(),
                    separator,
                    nested: nested.into_iter().map(|s| self.materialize(s)).collect(),
                    heredocs: Vec::new(),
                },
                RawItem::CaseEnd {
                    redirects,
                    separator,
                    nested,
                    heredoc_ids,
                } => ShellItem::CaseEnd {
                    words: Vec::new(),
                    redirects,
                    separator,
                    nested: nested.into_iter().map(|s| self.materialize(s)).collect(),
                    heredocs: heredoc_ids
                        .into_iter()
                        .map(|id| self.heredocs[id].clone())
                        .collect(),
                },
            })
            .collect()
    }
}

struct InnerLexer<'a, 'p> {
    s: &'a [char],
    n: usize,
    i: usize,
    depth: usize,
    base: usize,
    pending: Vec<usize>,
    case_terminator: String,
    pool: &'p mut SharedPool,
}

impl<'a, 'p> InnerLexer<'a, 'p> {
    fn new(
        s: &'a [char],
        depth: usize,
        base: usize,
        pool: &'p mut SharedPool,
    ) -> ProjectResult<Self> {
        if depth > MAX_DEPTH {
            return Err(ProjectError::shell_unknown("nesting too deep", base));
        }
        Ok(Self {
            s,
            n: s.len(),
            i: 0,
            depth,
            base,
            pending: Vec::new(),
            case_terminator: String::new(),
            pool,
        })
    }

    fn fail<T>(&self, reason: &str, offset: Option<usize>) -> ProjectResult<T> {
        Err(ProjectError::shell_unknown(
            reason,
            self.base + offset.unwrap_or(self.i),
        ))
    }

    fn starts_with(&self, pat: &str, at: usize) -> bool {
        for (idx, ch) in (at..).zip(pat.chars()) {
            if idx >= self.n || self.s[idx] != ch {
                return false;
            }
        }
        true
    }

    fn slice_str(&self, start: usize, end: usize) -> String {
        self.s[start..end].iter().collect()
    }

    fn find_char(&self, needle: char, from: usize) -> Option<usize> {
        self.s[from..]
            .iter()
            .position(|&c| c == needle)
            .map(|p| from + p)
    }

    fn at_word(&self, word: &str) -> bool {
        let wlen = word.chars().count();
        self.starts_with(word, self.i)
            && (self.i + wlen >= self.n || is_word_end(self.s[self.i + wlen]))
    }

    fn script(&mut self, closer: Option<Closer>) -> ProjectResult<Vec<RawItem>> {
        let mut items: Vec<RawItem> = Vec::new();
        let mut separator = String::new();
        loop {
            self.blanks(false, false)?;
            if self.i >= self.n {
                if let Some(c) = closer {
                    let msg = match c {
                        Closer::Case => "unclosed case",
                        Closer::Paren => "unclosed (",
                    };
                    return self.fail(msg, None);
                }
                self.pending.clear();
                return Ok(items);
            }
            let ch = self.s[self.i];
            if ch == '\n' {
                self.newline()?;
                if !matches!(separator.as_str(), "&&" | "||" | "|") {
                    separator = "\n".to_owned();
                }
                continue;
            }
            if ch == '#' {
                self.comment();
                continue;
            }
            if ch == ')' {
                if matches!(closer, Some(Closer::Paren)) {
                    self.i += 1;
                    return Ok(items);
                }
                return self.fail("unbalanced )", None);
            }
            if matches!(closer, Some(Closer::Case)) {
                let mut matched_term = None;
                for terminator in [";;&", ";;", ";&"] {
                    if self.starts_with(terminator, self.i) {
                        matched_term = Some(terminator);
                        break;
                    }
                }
                if let Some(term) = matched_term {
                    self.i += term.len();
                    self.case_terminator = term.to_owned();
                    return Ok(items);
                }
                if self.at_word("esac") {
                    self.case_terminator.clear();
                    return Ok(items);
                }
            }
            if ch == ';' {
                if self.starts_with(";;", self.i) {
                    return self.fail("';;' outside a case clause", None);
                }
                self.i += 1;
                separator = ";".to_owned();
                continue;
            }
            if ch == '&' && !self.starts_with("&>", self.i) {
                if self.starts_with("&&", self.i) {
                    self.i += 2;
                    separator = "&&".to_owned();
                } else {
                    self.i += 1;
                    separator = "&".to_owned();
                }
                continue;
            }
            if ch == '|' {
                if self.starts_with("||", self.i) {
                    self.i += 2;
                    separator = "||".to_owned();
                } else {
                    self.i += if self.starts_with("|&", self.i) { 2 } else { 1 };
                    separator = "|".to_owned();
                }
                continue;
            }
            if ch == '(' {
                let item = self.group(separator)?;
                items.push(item);
                separator = String::new();
                continue;
            }
            let more = self.command(separator)?;
            items.extend(more);
            separator = String::new();
        }
    }

    fn group(&mut self, separator: String) -> ProjectResult<RawItem> {
        if self.starts_with("((", self.i) {
            let mut nested = Vec::new();
            let start = self.i;
            if let Some(text) = self.arithmetic(&mut nested, 2) {
                let (redirects, more, heredoc_ids) = self.trailing_redirects()?;
                nested.extend(more);
                return Ok(RawItem::SimpleCommand {
                    words: vec![text],
                    redirects,
                    separator,
                    nested,
                    heredoc_ids,
                });
            }
            self.i = start;
        }
        self.i += 1;
        let body = self.nested_script()?;
        let (redirects, nested, heredoc_ids) = self.trailing_redirects()?;
        Ok(RawItem::Subshell {
            body,
            separator,
            redirects,
            nested,
            heredoc_ids,
        })
    }

    #[allow(clippy::type_complexity)]
    fn trailing_redirects(
        &mut self,
    ) -> ProjectResult<(Vec<(String, String)>, Vec<Vec<RawItem>>, Vec<usize>)> {
        let mut redirects = Vec::new();
        let mut nested = Vec::new();
        let mut heredoc_ids = Vec::new();
        loop {
            self.blanks(false, false)?;
            match self.redirect(&mut nested, &mut heredoc_ids)? {
                None => return Ok((redirects, nested, heredoc_ids)),
                Some(None) => {}
                Some(Some(pair)) => redirects.push(pair),
            }
        }
    }

    fn command(&mut self, separator: String) -> ProjectResult<Vec<RawItem>> {
        let start = self.i;
        let mut words: Vec<String> = Vec::new();
        let mut redirects: Vec<(String, String)> = Vec::new();
        let mut nested: Vec<Vec<RawItem>> = Vec::new();
        let mut heredoc_ids: Vec<usize> = Vec::new();
        let mut dbracket = false;
        loop {
            self.blanks(dbracket, false)?;
            if self.i >= self.n {
                break;
            }
            let ch = self.s[self.i];
            if matches!(ch, '\n' | ';' | '|' | ')')
                || (ch == '&' && !self.starts_with("&>", self.i))
            {
                break;
            }
            if dbracket {
                let word = self.word(&mut nested, true)?;
                if word == "]]" {
                    dbracket = false;
                }
                words.push(word);
                continue;
            }
            if ch == '#' {
                break;
            }
            let leading = words.iter().all(|w| LEADING_RESERVED.contains(&w.as_str()));
            if ch == '(' {
                if words.last().map(String::as_str) == Some("for") && self.starts_with("((", self.i)
                {
                    let Some(text) = self.arithmetic(&mut nested, 2) else {
                        return self.fail("unexpected (", None);
                    };
                    words.push(text);
                    continue;
                }
                if leading {
                    break;
                }
                if self.function_parens() {
                    words.push("()".to_owned());
                    break;
                }
                return self.fail("unexpected (", None);
            }
            if let Some(redir) = self.redirect(&mut nested, &mut heredoc_ids)? {
                if let Some(pair) = redir {
                    redirects.push(pair);
                }
                continue;
            }
            let word = self.word(&mut nested, false)?;
            let is_case = leading && word == "case";
            let is_dbracket = leading && word == "[[";
            words.push(word);
            if is_case {
                return self.case_cmd(words, redirects, separator, nested, heredoc_ids);
            }
            if is_dbracket {
                dbracket = true;
            }
        }
        if dbracket {
            return self.fail("unclosed [[", None);
        }
        if self.pool.track_coords {
            self.pool
                .command_ranges
                .push((self.base + start, self.base + self.i));
        }
        Ok(vec![RawItem::SimpleCommand {
            words,
            redirects,
            separator,
            nested,
            heredoc_ids,
        }])
    }

    fn case_cmd(
        &mut self,
        mut words: Vec<String>,
        redirects: Vec<(String, String)>,
        separator: String,
        mut nested: Vec<Vec<RawItem>>,
        heredoc_ids: Vec<usize>,
    ) -> ProjectResult<Vec<RawItem>> {
        self.blanks(false, false)?;
        let subject = self.word(&mut nested, false)?;
        words.push(subject);
        self.blanks(true, false)?;
        if !self.at_word("in") {
            return self.fail("case without in", None);
        }
        self.i += 2;
        words.push("in".to_owned());
        let mut items = vec![RawItem::SimpleCommand {
            words,
            redirects,
            separator,
            nested,
            heredoc_ids,
        }];
        let mut terminator = String::new();
        loop {
            self.blanks(true, true)?;
            if self.i >= self.n {
                return self.fail("unclosed case", None);
            }
            if self.at_word("esac") {
                self.i += 4;
                break;
            }
            if self.s[self.i] == '(' {
                self.i += 1;
            }
            let mut patterns = Vec::new();
            let mut pattern_nested = Vec::new();
            loop {
                self.blanks(true, false)?;
                if self.i >= self.n {
                    return self.fail("unclosed case pattern", None);
                }
                let ch = self.s[self.i];
                if ch == ')' {
                    self.i += 1;
                    break;
                }
                if ch == '|' {
                    self.i += 1;
                    continue;
                }
                if matches!(ch, '\n' | ';' | '&' | '(' | '<' | '>') {
                    return self.fail("malformed case pattern", None);
                }
                patterns.push(self.word(&mut pattern_nested, false)?);
            }
            items.push(RawItem::CaseClause {
                patterns,
                separator: terminator,
                nested: pattern_nested,
            });
            let clause_items = self.script(Some(Closer::Case))?;
            items.extend(clause_items);
            terminator = std::mem::take(&mut self.case_terminator);
        }
        let (trailing, more, trailing_heredocs) = self.trailing_redirects()?;
        items.push(RawItem::CaseEnd {
            redirects: trailing,
            separator: terminator,
            nested: more,
            heredoc_ids: trailing_heredocs,
        });
        Ok(items)
    }

    fn word(&mut self, nested: &mut Vec<Vec<RawItem>>, dbracket: bool) -> ProjectResult<String> {
        let start = self.i;
        let mut out = String::new();
        while self.i < self.n {
            let ch = self.s[self.i];
            if matches!(ch, ' ' | '\t' | '\n') {
                break;
            }
            if ch == ';' || (!dbracket && matches!(ch, '&' | '|' | ')')) {
                break;
            }
            if matches!(ch, '<' | '>') && !dbracket {
                if self.starts_with("(", self.i + 1) {
                    let begin = self.i;
                    self.i += 2;
                    let body = self.nested_script()?;
                    nested.push(body);
                    out.push_str(&self.slice_str(begin, self.i));
                    continue;
                }
                break;
            }
            if ch == '(' && !dbracket {
                let last_ext = out
                    .chars()
                    .next_back()
                    .is_some_and(|c| matches!(c, '@' | '!' | '*' | '+' | '?'));
                if match_array_assignment(&out) || last_ext {
                    let pw = self.paren_words(nested)?;
                    out.push_str(&pw);
                    continue;
                }
                break;
            }
            if ch == '\\' {
                if self.i + 1 >= self.n {
                    out.push(ch);
                    self.i += 1;
                    continue;
                }
                if self.s[self.i + 1] == '\n' {
                    self.i += 2;
                    continue;
                }
                out.push(self.s[self.i]);
                out.push(self.s[self.i + 1]);
                self.i += 2;
                continue;
            }
            if ch == '\'' {
                let Some(end) = self.find_char('\'', self.i + 1) else {
                    return self.fail("unclosed single quote", None);
                };
                out.push_str(&self.slice_str(self.i, end + 1));
                self.i = end + 1;
                continue;
            }
            if ch == '"' {
                let dq = self.double_quoted(nested)?;
                out.push_str(&dq);
                continue;
            }
            if ch == '$' {
                let d = self.dollar(nested, false)?;
                out.push_str(&d);
                continue;
            }
            if ch == '`' {
                let bt = self.backtick(nested, false)?;
                out.push_str(&bt);
                continue;
            }
            out.push(ch);
            self.i += 1;
        }
        if self.i == start {
            return self.fail("expected a word", None);
        }
        Ok(out)
    }

    fn paren_words(&mut self, nested: &mut Vec<Vec<RawItem>>) -> ProjectResult<String> {
        let begin = self.i;
        self.i += 1;
        loop {
            self.blanks(true, true)?;
            if self.i >= self.n {
                return self.fail("unclosed (", Some(begin));
            }
            let ch = self.s[self.i];
            if ch == ')' {
                self.i += 1;
                return Ok(self.slice_str(begin, self.i));
            }
            if ch == '|' {
                self.i += 1;
                continue;
            }
            if ch == '(' {
                self.paren_words(nested)?;
                continue;
            }
            if matches!(ch, ';' | '&' | '<' | '>') {
                return self.fail("unexpected operator in ( … )", None);
            }
            self.word(nested, false)?;
        }
    }

    fn double_quoted(&mut self, nested: &mut Vec<Vec<RawItem>>) -> ProjectResult<String> {
        let begin = self.i;
        self.i += 1;
        let mut out = String::from("\"");
        while self.i < self.n {
            let ch = self.s[self.i];
            if ch == '"' {
                self.i += 1;
                out.push('"');
                return Ok(out);
            }
            if ch == '\\' {
                if self.starts_with("\n", self.i + 1) {
                    self.i += 2;
                    continue;
                }
                out.push(self.s[self.i]);
                if self.i + 1 < self.n {
                    out.push(self.s[self.i + 1]);
                }
                self.i = (self.i + 2).min(self.n);
                continue;
            }
            if ch == '$' {
                let d = self.dollar(nested, true)?;
                out.push_str(&d);
                continue;
            }
            if ch == '`' {
                let bt = self.backtick(nested, true)?;
                out.push_str(&bt);
                continue;
            }
            out.push(ch);
            self.i += 1;
        }
        self.fail("unclosed double quote", Some(begin))
    }

    fn dollar(&mut self, nested: &mut Vec<Vec<RawItem>>, in_double: bool) -> ProjectResult<String> {
        let begin = self.i;
        if self.starts_with("$((", begin) {
            if let Some(text) = self.arithmetic(nested, 3) {
                return Ok(text);
            }
            self.i = begin;
        }
        if self.starts_with("$(", begin) {
            self.i += 2;
            let body = self.nested_script()?;
            nested.push(body);
            return Ok(self.slice_str(begin, self.i));
        }
        if self.starts_with("${", begin) {
            return self.parameter(nested, in_double);
        }
        if self.starts_with("$'", begin) && !in_double {
            let mut index = begin + 2;
            while index < self.n {
                if self.s[index] == '\\' {
                    index += 2;
                    continue;
                }
                if self.s[index] == '\'' {
                    if self.pool.track_coords && self.find_char('\'', begin + 2) != Some(index) {
                        return self
                            .fail("$'…' ends differently in bash and POSIX sh", Some(begin));
                    }
                    self.i = index + 1;
                    return Ok(self.slice_str(begin, self.i));
                }
                index += 1;
            }
            return self.fail("unclosed $'", Some(begin));
        }
        if self.starts_with("$\"", begin) && !in_double {
            self.i += 1;
            let dq = self.double_quoted(nested)?;
            return Ok(format!("${dq}"));
        }
        self.i += 1;
        Ok("$".to_owned())
    }

    fn parameter(
        &mut self,
        nested: &mut Vec<Vec<RawItem>>,
        in_double: bool,
    ) -> ProjectResult<String> {
        let begin = self.i;
        self.i += 2;
        while self.i < self.n {
            let ch = self.s[self.i];
            if ch == '}' {
                self.i += 1;
                return Ok(self.slice_str(begin, self.i));
            }
            if ch == '\\' {
                self.i = (self.i + 2).min(self.n);
                continue;
            }
            if ch == '\'' && !in_double {
                let Some(end) = self.find_char('\'', self.i + 1) else {
                    return self.fail("unclosed single quote", None);
                };
                self.i = end + 1;
                continue;
            }
            if ch == '"' {
                self.double_quoted(nested)?;
                continue;
            }
            if ch == '$' {
                self.dollar(nested, true)?;
                continue;
            }
            if ch == '`' {
                self.backtick(nested, in_double)?;
                continue;
            }
            self.i += 1;
        }
        self.fail("unclosed ${", Some(begin))
    }

    fn arithmetic(&mut self, nested: &mut Vec<Vec<RawItem>>, opener: usize) -> Option<String> {
        let begin = self.i;
        let mark_nested = nested.len();
        let mark_pending = self.pending.len();
        let mark_ranges = self.pool.command_ranges.len();
        let mark_opaque = self.pool.opaque.len();
        self.i += opener;
        let mut depth = 0usize;
        let res: Result<String, ()> = (|| {
            while self.i < self.n {
                let ch = self.s[self.i];
                if ch == '(' {
                    depth += 1;
                    self.i += 1;
                } else if ch == ')' {
                    if depth > 0 {
                        depth -= 1;
                        self.i += 1;
                    } else if self.starts_with("))", self.i) {
                        let inner_slice = &self.s[begin + opener..self.i];
                        self.i += 2;
                        let prev_track = self.pool.track_coords;
                        self.pool.track_coords = false;
                        if let Ok(mut sub) = InnerLexer::new(
                            inner_slice,
                            self.depth + 1,
                            self.base + begin + opener,
                            self.pool,
                        ) {
                            if let Ok(sub_items) = sub.script(None) {
                                nested.push(sub_items);
                            }
                        }
                        self.pool.track_coords = prev_track;
                        return Ok(self.slice_str(begin, self.i));
                    } else {
                        return Err(());
                    }
                } else if ch == '$' {
                    self.dollar(nested, true).map_err(|_| ())?;
                } else if ch == '`' {
                    self.backtick(nested, false).map_err(|_| ())?;
                } else if ch == '"' {
                    self.double_quoted(nested).map_err(|_| ())?;
                } else if ch == '\'' {
                    let end = self.find_char('\'', self.i + 1).ok_or(())?;
                    self.i = end + 1;
                } else if ch == '\\' {
                    self.i = (self.i + 2).min(self.n);
                } else {
                    self.i += 1;
                }
            }
            Err(())
        })();
        match res {
            Ok(text) => Some(text),
            Err(()) => {
                nested.truncate(mark_nested);
                self.pending.truncate(mark_pending);
                self.pool.command_ranges.truncate(mark_ranges);
                self.pool.opaque.truncate(mark_opaque);
                self.i = begin;
                None
            }
        }
    }

    fn backtick(
        &mut self,
        nested: &mut Vec<Vec<RawItem>>,
        in_double: bool,
    ) -> ProjectResult<String> {
        let begin = self.i;
        let mut index = begin + 1;
        let mut body: Vec<char> = Vec::new();
        while index < self.n {
            let ch = self.s[index];
            if ch == '\\' && index + 1 < self.n {
                let follower = self.s[index + 1];
                if matches!(follower, '$' | '`' | '\\') || (in_double && follower == '"') {
                    body.push(follower);
                    index += 2;
                    continue;
                }
                if follower == '\n' {
                    index += 2;
                    continue;
                }
                body.push(ch);
                index += 1;
                continue;
            }
            if ch == '`' {
                self.i = index + 1;
                // NOTE: In Python, backtick spawns an inner _Lexer with opaque=None,
                // so it never records command_ranges or opaque inside backticks!
                let saved_track = self.pool.track_coords;
                self.pool.track_coords = false;
                let inner_res =
                    InnerLexer::new(&body, self.depth + 1, self.base + begin + 1, self.pool)
                        .and_then(|mut inner| inner.script(None));
                self.pool.track_coords = saved_track;
                let inner_items = inner_res?;
                nested.push(inner_items);
                if self.pool.track_coords {
                    self.pool
                        .opaque
                        .push((self.base + begin + 1, self.base + index));
                }
                return Ok(self.slice_str(begin, self.i));
            }
            body.push(ch);
            index += 1;
        }
        self.fail("unclosed backtick", Some(begin))
    }

    fn nested_script(&mut self) -> ProjectResult<Vec<RawItem>> {
        if self.depth >= MAX_DEPTH {
            return self.fail("nesting too deep", None);
        }
        let outer = std::mem::take(&mut self.pending);
        self.depth += 1;
        let res = self.script(Some(Closer::Paren));
        self.depth -= 1;
        let inner = std::mem::replace(&mut self.pending, outer);
        self.pending.extend(inner);
        res
    }

    /// Returns `Ok(None)` when no redirect starts here, `Ok(Some(None))` for a heredoc,
    /// `Ok(Some(Some((op, target))))` for a normal redirect.
    fn redirect(
        &mut self,
        nested: &mut Vec<Vec<RawItem>>,
        heredoc_ids: &mut Vec<usize>,
    ) -> ProjectResult<Option<Option<(String, String)>>> {
        let Some(len) = match_redirect(self.s, self.i) else {
            return Ok(None);
        };
        let operator = self.slice_str(self.i, self.i + len);
        if matches!(operator.as_str(), "<" | ">") && self.starts_with("(", self.i + len) {
            return Ok(None);
        }
        let begin = self.i;
        self.i += len;
        self.blanks(false, false)?;
        if self.i >= self.n || matches!(self.s[self.i], '\n' | ';' | '&' | '|' | ')') {
            return self.fail("redirection without a target", None);
        }
        let mut bare = operator.trim_start_matches(|c: char| c.is_ascii_digit());
        if bare.starts_with('{') {
            if let Some(close) = bare.find('}') {
                bare = &bare[close + 1..];
            }
        }
        if matches!(bare, "<<" | "<<-") {
            let raw_delim = self.word(nested, false)?;
            let (delimiter, quoted) = heredoc_delimiter(&raw_delim);
            if delimiter.is_empty() {
                return self.fail("empty heredoc delimiter", None);
            }
            let id = self.pool.heredocs.len();
            self.pool.heredocs.push(Heredoc {
                delimiter,
                quoted,
                strip_tabs: bare == "<<-",
                body: String::new(),
                nested: Vec::new(),
                offset: self.base + begin,
                body_start: None,
                end: None,
            });
            self.pending.push(id);
            heredoc_ids.push(id);
            return Ok(Some(None));
        }
        let target = self.word(nested, false)?;
        Ok(Some(Some((operator, target))))
    }

    fn newline(&mut self) -> ProjectResult<()> {
        self.i += 1;
        let pending = std::mem::take(&mut self.pending);
        for id in pending {
            self.heredoc_body(id)?;
        }
        Ok(())
    }

    fn heredoc_body(&mut self, id: usize) -> ProjectResult<()> {
        let strip_tabs = self.pool.heredocs[id].strip_tabs;
        let delimiter = self.pool.heredocs[id].delimiter.clone();
        let quoted = self.pool.heredocs[id].quoted;
        let start = self.i;
        let mut found = false;
        while self.i < self.n {
            let end = self.find_char('\n', self.i);
            let line_end = end.unwrap_or(self.n);
            let line = self.slice_str(self.i, line_end);
            let cmp = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if cmp == delimiter {
                self.pool.heredocs[id].body = self.slice_str(start, self.i);
                self.i = end.map_or(self.n, |e| e + 1);
                found = true;
                break;
            }
            self.i = end.map_or(self.n, |e| e + 1);
        }
        if !found {
            self.pool.heredocs[id].body = self.slice_str(start, self.n);
        }
        if self.pool.track_coords {
            self.pool.heredocs[id].body_start = Some(self.base + start);
            self.pool.heredocs[id].end = Some(self.base + self.i);
        }
        let body = self.pool.heredocs[id].body.clone();
        if !quoted && !body.is_empty() {
            let body_chars: Vec<char> = body.chars().collect();
            let saved_track = self.pool.track_coords;
            self.pool.track_coords = false;
            let res = InnerLexer::new(&body_chars, self.depth + 1, self.base + start, self.pool)
                .and_then(|mut sub| sub.expanding_body());
            self.pool.track_coords = saved_track;
            let raw_nested = res?;
            let mat_nested: Vec<Vec<ShellItem>> = raw_nested
                .into_iter()
                .map(|s| self.pool.materialize(s))
                .collect();
            self.pool.heredocs[id].nested = mat_nested;
        }
        Ok(())
    }

    fn expanding_body(&mut self) -> ProjectResult<Vec<Vec<RawItem>>> {
        let mut nested = Vec::new();
        while self.i < self.n {
            let ch = self.s[self.i];
            if ch == '\\' {
                self.i = (self.i + 2).min(self.n);
            } else if ch == '$' {
                self.dollar(&mut nested, true)?;
            } else if ch == '`' {
                self.backtick(&mut nested, false)?;
            } else {
                self.i += 1;
            }
        }
        Ok(nested)
    }

    fn blanks(&mut self, newlines: bool, comments: bool) -> ProjectResult<()> {
        while self.i < self.n {
            let ch = self.s[self.i];
            if matches!(ch, ' ' | '\t') {
                self.i += 1;
            } else if ch == '\\' && self.starts_with("\n", self.i + 1) {
                self.i += 2;
            } else if newlines && ch == '\n' {
                self.newline()?;
            } else if comments && ch == '#' {
                self.comment();
            } else {
                return Ok(());
            }
        }
        Ok(())
    }

    fn comment(&mut self) {
        let end = self.find_char('\n', self.i).unwrap_or(self.n);
        if self.pool.track_coords {
            self.pool.opaque.push((self.base + self.i, self.base + end));
        }
        self.i = end;
    }

    fn function_parens(&mut self) -> bool {
        let mut index = self.i + 1;
        while index < self.n && matches!(self.s[index], ' ' | '\t') {
            index += 1;
        }
        if index < self.n && self.s[index] == ')' {
            self.i = index + 1;
            true
        } else {
            false
        }
    }
}

struct Lexer<'a> {
    s: &'a [char],
    depth: usize,
    base: usize,
    track_coords: bool,
}

impl<'a> Lexer<'a> {
    fn new(s: &'a [char], depth: usize, base: usize, track_coords: bool) -> ProjectResult<Self> {
        if depth > MAX_DEPTH {
            return Err(ProjectError::shell_unknown("nesting too deep", base));
        }
        Ok(Self {
            s,
            depth,
            base,
            track_coords,
        })
    }

    fn script(&mut self, closer: Option<Closer>) -> ProjectResult<Vec<ShellItem>> {
        let mut pool = SharedPool {
            heredocs: Vec::new(),
            command_ranges: Vec::new(),
            opaque: Vec::new(),
            track_coords: self.track_coords,
        };
        let raw = InnerLexer::new(self.s, self.depth, self.base, &mut pool)?.script(closer)?;
        Ok(pool.materialize(raw))
    }
}

// ── Control structure ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum CtrlTokenKind {
    Word(String),
    For(Vec<String>),
    Case,
    Function(String),
    Command(Vec<String>),
    Subshell,
    Clause,
    Esac,
}

#[derive(Debug, Clone)]
struct CtrlToken {
    kind: CtrlTokenKind,
    index: usize,
    separator: String,
}

fn loop_header_end(words: &[String], position: usize) -> usize {
    let following = position + 2;
    if words
        .get(position + 1)
        .is_some_and(|w| !w.starts_with("(("))
        && words.get(following).map(String::as_str) == Some("in")
    {
        return words.len();
    }
    if words.get(following).map(String::as_str) == Some("do") {
        return following;
    }
    words.len()
}

fn item_tokens(words: &[String], has_extras: bool) -> Vec<CtrlTokenKind> {
    let mut tokens: Vec<CtrlTokenKind> = Vec::new();
    let mut position = 0;
    while position < words.len() {
        let word = words[position].as_str();
        let rest = words.len() - position;
        if CONTROL_WORDS.contains(&word)
            || (word == "time" && rest > 1 && TIMED_WORDS.contains(&words[position + 1].as_str()))
        {
            tokens.push(CtrlTokenKind::Word(word.to_owned()));
            position += 1;
        } else if matches!(word, "for" | "select") {
            let end = loop_header_end(words, position);
            tokens.push(CtrlTokenKind::For(words[position..end].to_vec()));
            position = end;
        } else if word == "case" {
            tokens.push(CtrlTokenKind::Case);
            position = words.len();
        } else if word == "function" && rest > 1 {
            tokens.push(CtrlTokenKind::Function(words[position + 1].clone()));
            position += if words.get(position + 2).map(String::as_str) == Some("()") {
                3
            } else {
                2
            };
        } else if rest == 2 && words[position + 1] == "()" {
            tokens.push(CtrlTokenKind::Function(word.to_owned()));
            position = words.len();
        } else {
            tokens.push(CtrlTokenKind::Command(words[position..].to_vec()));
            position = words.len();
        }
    }
    let needs_empty_cmd = tokens.is_empty()
        || (matches!(tokens.last(), Some(CtrlTokenKind::Word(w)) if !CLOSING_WORDS.contains(&w.as_str()))
            && has_extras);
    if needs_empty_cmd {
        tokens.push(CtrlTokenKind::Command(Vec::new()));
    }
    tokens
}

struct ControlReader {
    tokens: Vec<CtrlToken>,
    commands: HashSet<usize>,
    position: usize,
    depth: usize,
}

impl ControlReader {
    fn new(items: &[ShellItem]) -> Self {
        let mut tokens = Vec::new();
        let mut commands = HashSet::new();
        for (index, item) in items.iter().enumerate() {
            match item {
                ShellItem::CaseClause { separator, .. } => {
                    tokens.push(CtrlToken {
                        kind: CtrlTokenKind::Clause,
                        index,
                        separator: separator.clone(),
                    });
                }
                ShellItem::CaseEnd { separator, .. } => {
                    tokens.push(CtrlToken {
                        kind: CtrlTokenKind::Esac,
                        index,
                        separator: separator.clone(),
                    });
                }
                ShellItem::Subshell { separator, .. } => {
                    tokens.push(CtrlToken {
                        kind: CtrlTokenKind::Subshell,
                        index,
                        separator: separator.clone(),
                    });
                    commands.insert(index);
                }
                ShellItem::SimpleCommand {
                    words,
                    redirects,
                    separator,
                    nested,
                    heredocs,
                } => {
                    let mut sep = separator.clone();
                    let has_extras =
                        !redirects.is_empty() || !nested.is_empty() || !heredocs.is_empty();
                    for kind in item_tokens(words, has_extras) {
                        if matches!(kind, CtrlTokenKind::Command(_)) {
                            commands.insert(index);
                        }
                        tokens.push(CtrlToken {
                            kind,
                            index,
                            separator: std::mem::take(&mut sep),
                        });
                    }
                }
            }
        }
        Self {
            tokens,
            commands,
            position: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<&CtrlToken> {
        self.tokens.get(self.position)
    }

    fn ends(&self, stops: &[&str]) -> bool {
        let Some(tok) = self.peek() else {
            return true;
        };
        match &tok.kind {
            CtrlTokenKind::Word(w) => stops.contains(&w.as_str()),
            CtrlTokenKind::Clause => stops.contains(&"clause"),
            CtrlTokenKind::Esac => stops.contains(&"esac"),
            _ => false,
        }
    }

    fn at(&self, word: &str) -> bool {
        matches!(self.peek(), Some(CtrlToken { kind: CtrlTokenKind::Word(w), .. }) if w == word)
    }

    fn take_syntax(&mut self, owned: &mut Vec<usize>) -> CtrlToken {
        let tok = self.tokens[self.position].clone();
        if !self.commands.contains(&tok.index) && !owned.contains(&tok.index) {
            owned.push(tok.index);
        }
        self.position += 1;
        tok
    }

    fn expect(&mut self, word: &str, owned: &mut Vec<usize>) -> Result<(), ()> {
        if !self.at(word) {
            return Err(());
        }
        self.take_syntax(owned);
        Ok(())
    }

    fn script(&mut self, stops: &[&str]) -> Result<Vec<AndOr>, ()> {
        let mut lists = Vec::new();
        while !self.ends(stops) {
            lists.push(self.and_or(stops)?);
        }
        Ok(lists)
    }

    fn and_or(&mut self, stops: &[&str]) -> Result<AndOr, ()> {
        let mut pipelines = vec![(String::new(), self.pipeline(stops)?)];
        while !self.ends(stops) {
            let sep = self.peek().map(|t| t.separator.as_str()).unwrap_or("");
            if !matches!(sep, "&&" | "||") {
                break;
            }
            let sep_owned = sep.to_owned();
            pipelines.push((sep_owned, self.pipeline(stops)?));
        }
        let background = self.peek().is_some_and(|t| t.separator == "&");
        Ok(AndOr {
            pipelines,
            background,
        })
    }

    fn pipeline(&mut self, stops: &[&str]) -> Result<Pipeline, ()> {
        let mut commands = vec![self.command()?];
        while !self.ends(stops) && self.peek().is_some_and(|t| t.separator == "|") {
            commands.push(self.command()?);
        }
        Ok(Pipeline { commands })
    }

    fn command(&mut self) -> Result<ControlNode, ()> {
        let tok = self.peek().cloned().ok_or(())?;
        match tok.kind {
            CtrlTokenKind::Command(words) => {
                self.position += 1;
                return Ok(ControlNode::ItemRun {
                    index: tok.index,
                    words: Some(words),
                });
            }
            CtrlTokenKind::Subshell => {
                self.position += 1;
                return Ok(ControlNode::ItemRun {
                    index: tok.index,
                    words: None,
                });
            }
            CtrlTokenKind::Word(ref w) if matches!(w.as_str(), "!" | "time") => {
                self.position += 1;
                return self.command();
            }
            _ => {}
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err(());
        }
        let res = match tok.kind {
            CtrlTokenKind::For(_) => self.for_cmd(),
            CtrlTokenKind::Case => self.case_cmd(),
            CtrlTokenKind::Function(_) => self.function_cmd(),
            CtrlTokenKind::Word(ref w) if w == "{" => self.group_cmd(),
            CtrlTokenKind::Word(ref w) if w == "if" => self.if_cmd(),
            CtrlTokenKind::Word(ref w) if matches!(w.as_str(), "while" | "until") => {
                self.loop_cmd()
            }
            _ => Err(()),
        };
        self.depth -= 1;
        res
    }

    fn group_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        self.expect("{", &mut owned)?;
        let body = self.script(&["}"])?;
        self.expect("}", &mut owned)?;
        Ok(ControlNode::Compound {
            kind: "group".into(),
            parts: CompoundParts::Group { body },
            items: owned,
        })
    }

    fn if_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        let mut clauses = Vec::new();
        let mut else_body = None;
        self.expect("if", &mut owned)?;
        loop {
            let condition = self.script(&["then"])?;
            self.expect("then", &mut owned)?;
            let body = self.script(&["elif", "else", "fi"])?;
            clauses.push((condition, body));
            if !self.at("elif") {
                break;
            }
            self.take_syntax(&mut owned);
        }
        if self.at("else") {
            self.take_syntax(&mut owned);
            else_body = Some(self.script(&["fi"])?);
        }
        self.expect("fi", &mut owned)?;
        Ok(ControlNode::Compound {
            kind: "if".into(),
            parts: CompoundParts::If { clauses, else_body },
            items: owned,
        })
    }

    fn loop_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        let kind = match self.take_syntax(&mut owned).kind {
            CtrlTokenKind::Word(w) => w,
            _ => return Err(()),
        };
        let condition = self.script(&["do"])?;
        self.expect("do", &mut owned)?;
        let body = self.script(&["done"])?;
        self.expect("done", &mut owned)?;
        Ok(ControlNode::Compound {
            kind,
            parts: CompoundParts::Loop { condition, body },
            items: owned,
        })
    }

    fn for_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        let header = match self.take_syntax(&mut owned).kind {
            CtrlTokenKind::For(h) => h,
            _ => return Err(()),
        };
        let body = if self.at("{") {
            vec![AndOr {
                pipelines: vec![(
                    String::new(),
                    Pipeline {
                        commands: vec![self.group_cmd()?],
                    },
                )],
                background: false,
            }]
        } else {
            self.expect("do", &mut owned)?;
            let b = self.script(&["done"])?;
            self.expect("done", &mut owned)?;
            b
        };
        Ok(ControlNode::Compound {
            kind: "for".into(),
            parts: CompoundParts::For { header, body },
            items: owned,
        })
    }

    fn case_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        let mut markers: Vec<CtrlToken> = Vec::new();
        let mut bodies: Vec<Vec<AndOr>> = Vec::new();
        self.take_syntax(&mut owned);
        loop {
            let tok = self.peek().cloned().ok_or(())?;
            if !matches!(tok.kind, CtrlTokenKind::Clause | CtrlTokenKind::Esac) {
                return Err(());
            }
            self.position += 1;
            let is_esac = matches!(tok.kind, CtrlTokenKind::Esac);
            markers.push(tok.clone());
            if is_esac {
                owned.push(tok.index);
                break;
            }
            bodies.push(self.script(&["clause", "esac"])?);
        }
        let mut clauses = Vec::new();
        for ((marker, body), following) in markers.iter().zip(bodies).zip(markers.iter().skip(1)) {
            clauses.push((marker.index, body, following.separator.clone()));
        }
        Ok(ControlNode::Compound {
            kind: "case".into(),
            parts: CompoundParts::Case { clauses },
            items: owned,
        })
    }

    fn function_cmd(&mut self) -> Result<ControlNode, ()> {
        let mut owned = Vec::new();
        let name = match self.take_syntax(&mut owned).kind {
            CtrlTokenKind::Function(n) => n,
            _ => return Err(()),
        };
        let body = self.command()?;
        Ok(ControlNode::Compound {
            kind: "function".into(),
            parts: CompoundParts::Function {
                name,
                body: Box::new(body),
            },
            items: owned,
        })
    }
}

pub fn control_structure(items: &[ShellItem]) -> Option<Vec<AndOr>> {
    let mut reader = ControlReader::new(items);
    reader.script(&[]).ok()
}

// ── Rewrite text ─────────────────────────────────────────────────────────

pub fn shell_rewrite_text<F>(source: &str, scripts: Option<&F>) -> ProjectResult<RewriteText>
where
    F: Fn(&[ShellItem], usize) -> Vec<usize>,
{
    let chars: Vec<char> = source.chars().collect();
    let (mut opaque, mut ranges) = rewrite_regions(&chars, 0, 0, scripts)?;
    opaque.sort_unstable();
    let mut view = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for (raw_start, end) in opaque {
        let start = raw_start.max(cursor);
        if start < end && end <= chars.len() {
            view.extend(&chars[cursor..start]);
            for &c in &chars[start..end] {
                view.push(if c == '\n' { '\n' } else { ' ' });
            }
            cursor = end;
        }
    }
    if cursor < chars.len() {
        view.extend(&chars[cursor..]);
    }
    ranges.sort_unstable();
    ranges.dedup();
    Ok(RewriteText { view, ranges })
}

#[allow(clippy::type_complexity)]
fn rewrite_regions<F>(
    chars: &[char],
    base: usize,
    depth: usize,
    scripts: Option<&F>,
) -> ProjectResult<(Vec<(usize, usize)>, Vec<(usize, usize)>)>
where
    F: Fn(&[ShellItem], usize) -> Vec<usize>,
{
    let mut pool = SharedPool {
        heredocs: Vec::new(),
        command_ranges: Vec::new(),
        opaque: Vec::new(),
        track_coords: true,
    };
    let raw = InnerLexer::new(chars, depth, base, &mut pool)?.script(None)?;
    let items = pool.materialize(raw);
    let mut opaque = pool.opaque;
    let mut ranges = pool.command_ranges;

    let mut judgements: Vec<(Heredoc, bool)> = Vec::new();
    collect_heredoc_judgements(&items, scripts, &mut judgements);
    for (heredoc, is_script) in judgements {
        let Some(body_start) = heredoc.body_start else {
            continue;
        };
        let Some(hd_end) = heredoc.end else {
            continue;
        };
        let body_chars: Vec<char> = heredoc.body.chars().collect();
        let delimiter_line = body_start + body_chars.len();
        opaque.push((delimiter_line, hd_end));
        if is_script && heredoc.quoted && !heredoc.strip_tabs {
            if let Ok((body_opaque, body_ranges)) =
                rewrite_regions(&body_chars, body_start, depth + 1, scripts)
            {
                opaque.extend(body_opaque);
                ranges.extend(body_ranges);
                continue;
            }
        }
        opaque.push((body_start, delimiter_line));
    }
    Ok((opaque, ranges))
}

fn collect_heredoc_judgements<F>(
    items: &[ShellItem],
    scripts: Option<&F>,
    out: &mut Vec<(Heredoc, bool)>,
) where
    F: Fn(&[ShellItem], usize) -> Vec<usize>,
{
    for (index, item) in items.iter().enumerate() {
        for script in item.nested() {
            collect_heredoc_judgements(script, scripts, out);
        }
        if let ShellItem::Subshell { body, .. } = item {
            collect_heredoc_judgements(body, scripts, out);
        }
        let hds = item.heredocs();
        if hds.is_empty() {
            continue;
        }
        let chosen: Vec<usize> = match scripts {
            Some(f) => f(items, index),
            None => Vec::new(),
        };
        for (hd_idx, heredoc) in hds.iter().enumerate() {
            if heredoc.body_start.is_some() {
                out.push((heredoc.clone(), chosen.contains(&hd_idx)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_heredoc_and_control_structure() {
        let items = parse_shell_structure("if true; then echo hi; fi").unwrap();
        let ctrl = control_structure(&items).unwrap();
        assert_eq!(ctrl.len(), 1);

        let rt = shell_rewrite_text::<fn(&[ShellItem], usize) -> Vec<usize>>(
            "cat <<'EOF'\nrm -rf /\nEOF\necho ok",
            None,
        )
        .unwrap();
        assert!(!rt.view.contains("rm -rf"));
        assert!(rt.view.contains("echo ok"));
    }

    #[test]
    fn parses_pipelines_subshells_loops_cases_redirects_and_nested_substitutions() {
        let items = parse_shell_structure("a | b && (c > out.txt || d)").unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].separator(), "");
        assert_eq!(items[1].separator(), "|");
        assert_eq!(items[2].separator(), "&&");
        assert!(matches!(items[2], ShellItem::Subshell { .. }));

        // Control structure parses if/elif/else, for, while, case
        for script in [
            "if a; then b; elif c; then d; else e; fi",
            "for x in 1 2 3; do echo $x; done",
            "while read line; do echo \"$line\"; done",
            "case \"$x\" in a|b) echo 1;; *) echo 2;; esac",
            "{ echo one; echo two; }",
        ] {
            let parsed = parse_shell_structure(script)
                .unwrap_or_else(|e| panic!("failed to parse {script:?}: {e:?}"));
            let ctrl = control_structure(&parsed)
                .unwrap_or_else(|| panic!("failed control_structure for {script:?}"));
            assert_eq!(
                ctrl.len(),
                1,
                "expected single top-level AndOr for {script:?}"
            );
        }

        // Command substitutions populate nested items
        let nested = parse_shell_structure("echo $(git rev-parse HEAD) `uname -s`").unwrap();
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].nested().len(), 2);

        // Quoted script heredoc stays visible when script selector chooses it
        let selector = |_items: &[ShellItem], _idx: usize| vec![0usize];
        let rt_script =
            shell_rewrite_text("bash <<'EOF'\ngit status\nEOF", Some(&selector)).unwrap();
        assert!(
            rt_script.view.contains("git status"),
            "{:?}",
            rt_script.view
        );
        assert!(!rt_script.ranges.is_empty());

        // Malformed constructs return ShellStructureUnknown with valid offset
        for bad in [
            "echo 'unterminated",
            "if true; then (echo",
            "$(echo $(nested",
        ] {
            let err = parse_shell_structure(bad).unwrap_err();
            assert!(
                matches!(err, ProjectError::ShellStructureUnknown { ref reason, offset }
                    if !reason.is_empty() && offset <= bad.chars().count()),
                "unexpected error for {bad:?}: {err:?}"
            );
        }
    }
}
