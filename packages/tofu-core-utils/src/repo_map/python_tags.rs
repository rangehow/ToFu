//! Pure-Rust Python definition extractor matching `lib/repo_map/outline._extract_python_tags`.
//!
//! Performs faithful Python 3 lexical analysis (indentation, strings, raw/f-strings,
//! comments, implicit/explicit line joining, Unicode identifiers, physical UTF-8
//! byte columns) and recursive-descent statement/suite parsing so that:
//!   - `def`, `async def`, `class` definitions emit preorder tags with exact
//!     body-only indentation depth (never descending into `if`/`for`/`try`/`with`/etc.).
//!   - Top-level (`indent == 0`) public uppercase constant `Assign` targets
//!     (`target.isupper() && len >= 3 && !startswith('_')`) emit `var` tags.
//!   - Signatures match `ast.get_source_segment(source, node).splitlines()[0].strip()[:160]`
//!     using exact physical lines (`source.split('\n')`) and UTF-8 byte offsets.
//!   - Any syntax error, NUL byte, BOM, unbalanced bracket, unclosed string, or
//!     invalid indentation returns `[]`.

use serde::Serialize;

use crate::repo_map::wire::{py_first_line, py_strip, truncate_chars};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtractedTag {
    pub name: String,
    pub line: usize,
    pub kind: &'static str,
    pub signature: String,
    pub indent: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Ident(String),
    Number,
    Str,
    Punct(&'static str),
    Newline,
    Indent,
    Dedent,
    Eof,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    line: usize,
    start_col: usize,
    end_line: usize,
    end_col: usize,
}

const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

fn is_keyword(s: &str) -> bool {
    KEYWORDS.binary_search(&s).is_ok()
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn is_python_upper(s: &str) -> bool {
    let mut has_cased = false;
    for ch in s.chars() {
        if ch.is_lowercase() {
            return false;
        }
        if ch.is_uppercase() {
            has_cased = true;
        }
    }
    has_cased
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    line_start: usize,
    bracket_stack: Vec<u8>,
    indent_stack: Vec<(usize, usize)>, // (spaces, tabs) or normalized indent key
    at_line_start: bool,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            line_start: 0,
            bracket_stack: Vec::new(),
            indent_stack: vec![(0, 0)],
            at_line_start: true,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn col(&self) -> usize {
        self.pos - self.line_start
    }

    fn advance_newline(&mut self) {
        if self.peek() == Some(b'\r') {
            self.pos += 1;
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            }
        } else if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        self.line += 1;
        self.line_start = self.pos;
    }

    fn tokenize(mut self) -> Result<Vec<Token>, ()> {
        // Python `ast.parse(str)` rejects NUL bytes and leading U+FEFF BOM.
        if self.bytes.contains(&0) || self.src.starts_with('\u{FEFF}') {
            return Err(());
        }

        let mut tokens = Vec::new();
        while self.pos < self.bytes.len() {
            if self.at_line_start && self.bracket_stack.is_empty() {
                self.handle_indentation(&mut tokens)?;
                if self.pos >= self.bytes.len() {
                    break;
                }
            }

            let b = self.bytes[self.pos];
            match b {
                b' ' | b'\t' | b'\x0c' => {
                    self.pos += 1;
                }
                b'#' => {
                    while let Some(c) = self.peek() {
                        if c == b'\n' || c == b'\r' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                b'\\' => {
                    // Explicit line continuation
                    self.pos += 1;
                    if matches!(self.peek(), Some(b'\n' | b'\r')) {
                        self.advance_newline();
                    } else {
                        return Err(());
                    }
                }
                b'\n' | b'\r' => {
                    let ln = self.line;
                    let c = self.col();
                    self.advance_newline();
                    if self.bracket_stack.is_empty() && !self.at_line_start {
                        tokens.push(Token {
                            kind: TokKind::Newline,
                            line: ln,
                            start_col: c,
                            end_line: ln,
                            end_col: c,
                        });
                        self.at_line_start = true;
                    }
                }
                b'\'' | b'"' => {
                    self.at_line_start = false;
                    let tok = self.lex_string(false, self.line, self.col())?;
                    tokens.push(tok);
                }
                b'0'..=b'9' => {
                    self.at_line_start = false;
                    tokens.push(self.lex_number()?);
                }
                b'(' | b'[' | b'{' => {
                    self.at_line_start = false;
                    let ln = self.line;
                    let sc = self.col();
                    self.bracket_stack.push(b);
                    self.pos += 1;
                    let p = match b {
                        b'(' => "(",
                        b'[' => "[",
                        _ => "{",
                    };
                    tokens.push(Token {
                        kind: TokKind::Punct(p),
                        line: ln,
                        start_col: sc,
                        end_line: ln,
                        end_col: sc + 1,
                    });
                }
                b')' | b']' | b'}' => {
                    self.at_line_start = false;
                    let expected = match b {
                        b')' => b'(',
                        b']' => b'[',
                        _ => b'{',
                    };
                    if self.bracket_stack.pop() != Some(expected) {
                        return Err(());
                    }
                    let ln = self.line;
                    let sc = self.col();
                    self.pos += 1;
                    let p = match b {
                        b')' => ")",
                        b']' => "]",
                        _ => "}",
                    };
                    tokens.push(Token {
                        kind: TokKind::Punct(p),
                        line: ln,
                        start_col: sc,
                        end_line: ln,
                        end_col: sc + 1,
                    });
                }
                b'.' => {
                    self.at_line_start = false;
                    if matches!(self.peek_at(1), Some(b'0'..=b'9')) {
                        tokens.push(self.lex_number()?);
                    } else if self.peek_at(1) == Some(b'.') && self.peek_at(2) == Some(b'.') {
                        let ln = self.line;
                        let sc = self.col();
                        self.pos += 3;
                        tokens.push(Token {
                            kind: TokKind::Punct("..."),
                            line: ln,
                            start_col: sc,
                            end_line: ln,
                            end_col: sc + 3,
                        });
                    } else {
                        let ln = self.line;
                        let sc = self.col();
                        self.pos += 1;
                        tokens.push(Token {
                            kind: TokKind::Punct("."),
                            line: ln,
                            start_col: sc,
                            end_line: ln,
                            end_col: sc + 1,
                        });
                    }
                }
                _ => {
                    if let Some(ch) = self.peek_char() {
                        if is_ident_start(ch) {
                            self.at_line_start = false;
                            tokens.push(self.lex_ident_or_prefixed_string()?);
                            continue;
                        }
                    }
                    if let Some(tok) = self.lex_operator() {
                        self.at_line_start = false;
                        tokens.push(tok);
                    } else {
                        return Err(());
                    }
                }
            }
        }

        if !self.bracket_stack.is_empty() {
            return Err(());
        }

        if !self.at_line_start {
            tokens.push(Token {
                kind: TokKind::Newline,
                line: self.line,
                start_col: self.col(),
                end_line: self.line,
                end_col: self.col(),
            });
        }
        while self.indent_stack.len() > 1 {
            self.indent_stack.pop();
            tokens.push(Token {
                kind: TokKind::Dedent,
                line: self.line,
                start_col: self.col(),
                end_line: self.line,
                end_col: self.col(),
            });
        }
        tokens.push(Token {
            kind: TokKind::Eof,
            line: self.line,
            start_col: self.col(),
            end_line: self.line,
            end_col: self.col(),
        });
        Ok(tokens)
    }

    fn handle_indentation(&mut self, tokens: &mut Vec<Token>) -> Result<(), ()> {
        loop {
            let mut spaces = 0usize;
            let mut tabs = 0usize;
            while let Some(b) = self.peek() {
                match b {
                    b' ' => {
                        spaces += 1;
                        self.pos += 1;
                    }
                    b'\t' => {
                        tabs += 1;
                        self.pos += 1;
                    }
                    b'\x0c' => {
                        spaces = 0;
                        tabs = 0;
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
            match self.peek() {
                None => return Ok(()),
                Some(b'\n' | b'\r') => {
                    self.advance_newline();
                    continue;
                }
                Some(b'#') => {
                    while let Some(c) = self.peek() {
                        if c == b'\n' || c == b'\r' {
                            break;
                        }
                        self.pos += 1;
                    }
                    if matches!(self.peek(), Some(b'\n' | b'\r')) {
                        self.advance_newline();
                        continue;
                    }
                    return Ok(());
                }
                _ => {}
            }

            // Compute Python 3 tab-expanded width (tab = 8 columns) and reject inconsistent
            // mixed-tab/space ambiguity against the current indent stack.
            let cur = (spaces, tabs);
            let top = *self.indent_stack.last().unwrap_or(&(0, 0));
            let cur_w = cur.0 + cur.1 * 8;
            let top_w = top.0 + top.1 * 8;
            if cur == top {
                // Same indent
            } else if cur_w > top_w {
                // Check strict monotonicity in both spaces and tabs if tabs are mixed
                if cur.0 < top.0 || cur.1 < top.1 {
                    return Err(());
                }
                self.indent_stack.push(cur);
                tokens.push(Token {
                    kind: TokKind::Indent,
                    line: self.line,
                    start_col: 0,
                    end_line: self.line,
                    end_col: self.col(),
                });
            } else {
                while let Some(&t) = self.indent_stack.last() {
                    if t == cur {
                        break;
                    }
                    if t.0 + t.1 * 8 < cur_w {
                        return Err(());
                    }
                    self.indent_stack.pop();
                    tokens.push(Token {
                        kind: TokKind::Dedent,
                        line: self.line,
                        start_col: 0,
                        end_line: self.line,
                        end_col: self.col(),
                    });
                }
                if self.indent_stack.last() != Some(&cur) {
                    return Err(());
                }
            }
            self.at_line_start = false;
            return Ok(());
        }
    }

    fn lex_ident_or_prefixed_string(&mut self) -> Result<Token, ()> {
        let start_line = self.line;
        let start_col = self.col();
        let start_pos = self.pos;
        while let Some(ch) = self.peek_char() {
            if is_ident_continue(ch) {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let text = &self.src[start_pos..self.pos];
        if matches!(self.peek(), Some(b'\'' | b'"')) && is_string_prefix(text) {
            let lower = text.to_ascii_lowercase();
            let fstr = lower.contains('f') || lower.contains('t');
            return self.lex_string(fstr, start_line, start_col);
        }
        Ok(Token {
            kind: TokKind::Ident(text.to_string()),
            line: start_line,
            start_col,
            end_line: self.line,
            end_col: self.col(),
        })
    }

    fn lex_string(&mut self, fstr: bool, start_line: usize, start_col: usize) -> Result<Token, ()> {
        let quote = self.peek().ok_or(())?;
        let triple = self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote);
        self.pos += if triple { 3 } else { 1 };

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'\\' {
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return Err(());
                }
                if matches!(self.peek(), Some(b'\n' | b'\r')) {
                    self.advance_newline();
                } else if let Some(ch) = self.peek_char() {
                    self.pos += ch.len_utf8();
                } else {
                    return Err(());
                }
                continue;
            }
            if b == b'\n' || b == b'\r' {
                if !triple {
                    return Err(());
                }
                self.advance_newline();
                continue;
            }
            if fstr && b == b'{' {
                if self.peek_at(1) == Some(b'{') {
                    self.pos += 2;
                    continue;
                }
                // Consume balanced f-string interpolation expression (supports Python 3.12 nested quotes).
                self.pos += 1;
                self.consume_fstring_expr()?;
                continue;
            }
            if b == quote {
                if triple {
                    if self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote) {
                        self.pos += 3;
                        return Ok(Token {
                            kind: TokKind::Str,
                            line: start_line,
                            start_col,
                            end_line: self.line,
                            end_col: self.col(),
                        });
                    }
                    self.pos += 1;
                } else {
                    self.pos += 1;
                    return Ok(Token {
                        kind: TokKind::Str,
                        line: start_line,
                        start_col,
                        end_line: self.line,
                        end_col: self.col(),
                    });
                }
                continue;
            }
            if let Some(ch) = self.peek_char() {
                self.pos += ch.len_utf8();
            } else {
                return Err(());
            }
        }
        Err(())
    }

    fn consume_fstring_expr(&mut self) -> Result<(), ()> {
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            let b = self.bytes[self.pos];
            match b {
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                }
                b'\'' | b'"' => {
                    let _ = self.lex_string(false, self.line, self.col())?;
                }
                b'#' => {
                    while let Some(c) = self.peek() {
                        if c == b'\n' || c == b'\r' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                b'\n' | b'\r' => {
                    self.advance_newline();
                }
                _ => {
                    if let Some(ch) = self.peek_char() {
                        if is_ident_start(ch) {
                            let sp = self.pos;
                            while let Some(c2) = self.peek_char() {
                                if is_ident_continue(c2) {
                                    self.pos += c2.len_utf8();
                                } else {
                                    break;
                                }
                            }
                            let word = &self.src[sp..self.pos];
                            if matches!(self.peek(), Some(b'\'' | b'"')) && is_string_prefix(word) {
                                let lo = word.to_ascii_lowercase();
                                let _ = self.lex_string(
                                    lo.contains('f') || lo.contains('t'),
                                    self.line,
                                    self.col(),
                                )?;
                            }
                        } else {
                            self.pos += ch.len_utf8();
                        }
                    } else {
                        return Err(());
                    }
                }
            }
        }
        if depth != 0 {
            return Err(());
        }
        Ok(())
    }

    fn lex_number(&mut self) -> Result<Token, ()> {
        let start_line = self.line;
        let start_col = self.col();
        if self.peek() == Some(b'0')
            && matches!(
                self.peek_at(1),
                Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
            )
        {
            self.pos += 2;
            let mut digits = 0;
            while let Some(b) = self.peek() {
                if b.is_ascii_hexdigit() || b == b'_' {
                    if b != b'_' {
                        digits += 1;
                    }
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if digits == 0 {
                return Err(());
            }
            return Ok(Token {
                kind: TokKind::Number,
                line: start_line,
                start_col,
                end_line: self.line,
                end_col: self.col(),
            });
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while let Some(b) = self.peek() {
                if b.is_ascii_digit() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let mut exp_digits = 0;
            while let Some(b) = self.peek() {
                if b.is_ascii_digit() || b == b'_' {
                    if b != b'_' {
                        exp_digits += 1;
                    }
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if exp_digits == 0 {
                return Err(());
            }
        }
        if matches!(self.peek(), Some(b'j' | b'J')) {
            self.pos += 1;
        }
        Ok(Token {
            kind: TokKind::Number,
            line: start_line,
            start_col,
            end_line: self.line,
            end_col: self.col(),
        })
    }

    fn lex_operator(&mut self) -> Option<Token> {
        let ln = self.line;
        let sc = self.col();
        let rem = &self.src[self.pos..];
        const THREE: &[&str] = &["**=", "//=", "<<=", ">>="];
        for &op in THREE {
            if rem.starts_with(op) {
                self.pos += 3;
                return Some(Token {
                    kind: TokKind::Punct(op),
                    line: ln,
                    start_col: sc,
                    end_line: ln,
                    end_col: sc + 3,
                });
            }
        }
        const TWO: &[&str] = &[
            "==", "!=", "<=", ">=", ":=", "->", "**", "//", "<<", ">>", "+=", "-=", "*=", "/=",
            "%=", "&=", "|=", "^=", "@=",
        ];
        for &op in TWO {
            if rem.starts_with(op) {
                self.pos += 2;
                return Some(Token {
                    kind: TokKind::Punct(op),
                    line: ln,
                    start_col: sc,
                    end_line: ln,
                    end_col: sc + 2,
                });
            }
        }
        let one: &'static str = match self.bytes[self.pos] {
            b':' => ":",
            b';' => ";",
            b',' => ",",
            b'=' => "=",
            b'@' => "@",
            b'+' => "+",
            b'-' => "-",
            b'*' => "*",
            b'/' => "/",
            b'%' => "%",
            b'&' => "&",
            b'|' => "|",
            b'^' => "^",
            b'~' => "~",
            b'<' => "<",
            b'>' => ">",
            b'!' => "!",
            _ => return None,
        };
        self.pos += 1;
        Some(Token {
            kind: TokKind::Punct(one),
            line: ln,
            start_col: sc,
            end_line: ln,
            end_col: sc + 1,
        })
    }
}

fn is_string_prefix(s: &str) -> bool {
    matches!(
        s,
        "r" | "R"
            | "u"
            | "U"
            | "b"
            | "B"
            | "f"
            | "F"
            | "t"
            | "T"
            | "rb"
            | "rB"
            | "Rb"
            | "RB"
            | "br"
            | "bR"
            | "Br"
            | "BR"
            | "rf"
            | "rF"
            | "Rf"
            | "RF"
            | "fr"
            | "fR"
            | "Fr"
            | "FR"
            | "rt"
            | "rT"
            | "Rt"
            | "RT"
            | "tr"
            | "tR"
            | "Tr"
            | "TR"
    )
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    tokens: Vec<Token>,
    idx: usize,
    tags: Vec<ExtractedTag>,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            lines: source.split('\n').collect(),
            tokens,
            idx: 0,
            tags: Vec::new(),
        }
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.idx]
    }

    fn peek_next(&self) -> Option<&Token> {
        self.tokens.get(self.idx + 1)
    }

    fn bump(&mut self) -> Token {
        let tok = self.tokens[self.idx].clone();
        if self.idx + 1 < self.tokens.len() {
            self.idx += 1;
        }
        tok
    }

    fn is_ident_val(&self, expected: &str) -> bool {
        matches!(&self.peek().kind, TokKind::Ident(s) if s == expected)
    }

    fn is_punct(&self, expected: &str) -> bool {
        matches!(self.peek().kind, TokKind::Punct(p) if p == expected)
    }

    fn signature(
        &self,
        start_line: usize,
        start_col: usize,
        end_line: usize,
        end_col: usize,
    ) -> String {
        let Some(&phys_line) = self.lines.get(start_line.saturating_sub(1)) else {
            return String::new();
        };
        let bytes = phys_line.as_bytes();
        if start_col > bytes.len() {
            return String::new();
        }
        let slice = if end_line == start_line {
            let end = end_col.min(bytes.len()).max(start_col);
            &bytes[start_col..end]
        } else {
            &bytes[start_col..]
        };
        let seg = std::str::from_utf8(slice).unwrap_or("");
        let head = py_first_line(seg);
        truncate_chars(py_strip(head), 160)
    }

    fn parse_module(&mut self) -> Result<(), ()> {
        while !matches!(self.peek().kind, TokKind::Eof) {
            self.parse_stmt(0, true)?;
        }
        Ok(())
    }

    fn parse_stmt(&mut self, indent: usize, collect: bool) -> Result<(), ()> {
        match &self.peek().kind {
            TokKind::Newline => {
                self.bump();
                Ok(())
            }
            TokKind::Punct("@") => self.parse_decorated(indent, collect),
            TokKind::Ident(kw) => match kw.as_str() {
                "def" => self.parse_funcdef(false, indent, collect),
                "async" => {
                    if let Some(next) = self.peek_next() {
                        match &next.kind {
                            TokKind::Ident(n) if n == "def" => {
                                self.parse_funcdef(true, indent, collect)
                            }
                            TokKind::Ident(n) if n == "for" || n == "with" => {
                                self.bump(); // consume async
                                self.parse_compound_other()
                            }
                            _ => Err(()),
                        }
                    } else {
                        Err(())
                    }
                }
                "class" => self.parse_classdef(indent, collect),
                "if" | "for" | "while" | "with" | "try" => self.parse_compound_other(),
                "match" if self.looks_like_match_stmt() => self.parse_match_stmt(),
                "elif" | "else" | "except" | "finally" => Err(()),
                _ => self.parse_simple_stmt_line(indent, collect),
            },
            TokKind::Indent | TokKind::Dedent | TokKind::Eof => Err(()),
            _ => self.parse_simple_stmt_line(indent, collect),
        }
    }

    fn parse_decorated(&mut self, indent: usize, collect: bool) -> Result<(), ()> {
        while self.is_punct("@") {
            self.bump();
            let mut had_expr = false;
            let mut depth = 0usize;
            while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                match self.peek().kind {
                    TokKind::Punct("(" | "[" | "{") => depth += 1,
                    TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                    _ => {}
                }
                had_expr = true;
                self.bump();
            }
            if !had_expr || depth != 0 || !matches!(self.peek().kind, TokKind::Newline) {
                return Err(());
            }
            self.bump(); // consume Newline
        }
        if self.is_ident_val("def") {
            self.parse_funcdef(false, indent, collect)
        } else if self.is_ident_val("async")
            && matches!(self.peek_next().map(|t| &t.kind), Some(TokKind::Ident(s)) if s == "def")
        {
            self.parse_funcdef(true, indent, collect)
        } else if self.is_ident_val("class") {
            self.parse_classdef(indent, collect)
        } else {
            Err(())
        }
    }

    fn parse_funcdef(&mut self, is_async: bool, indent: usize, collect: bool) -> Result<(), ()> {
        let start_tok = self.bump(); // `async` or `def`
        if is_async {
            if !self.is_ident_val("def") {
                return Err(());
            }
            self.bump();
        }
        let name = match &self.peek().kind {
            TokKind::Ident(s) if !is_keyword(s) => s.clone(),
            _ => return Err(()),
        };
        self.bump();

        // Optional PEP 695 type parameter list `[T, ...]`
        if self.is_punct("[") {
            self.skip_balanced("[", "]")?;
        }
        // Required parameter list `(...)`
        if !self.is_punct("(") {
            return Err(());
        }
        self.skip_balanced("(", ")")?;

        // Optional return annotation `-> expr`
        if self.is_punct("->") {
            self.bump();
            let mut had_ret = false;
            let mut depth = 0usize;
            while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                if depth == 0 && self.is_punct(":") {
                    break;
                }
                match self.peek().kind {
                    TokKind::Punct("(" | "[" | "{") => depth += 1,
                    TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                    _ => {}
                }
                had_ret = true;
                self.bump();
            }
            if !had_ret {
                return Err(());
            }
        }

        if !self.is_punct(":") {
            return Err(());
        }
        self.bump(); // consume `:`

        // Emit tag BEFORE recursing into body (preorder!) and fix up signature
        // once we know whether the suite is single-line or multi-line.
        let tag_pos = if collect {
            let pos = self.tags.len();
            self.tags.push(ExtractedTag {
                name,
                line: start_tok.line,
                kind: "def",
                signature: String::new(),
                indent,
            });
            Some(pos)
        } else {
            None
        };

        let (end_line, end_col) = self.parse_suite(indent + 1, collect)?;
        if let Some(pos) = tag_pos {
            self.tags[pos].signature =
                self.signature(start_tok.line, start_tok.start_col, end_line, end_col);
        }
        Ok(())
    }

    fn parse_classdef(&mut self, indent: usize, collect: bool) -> Result<(), ()> {
        let start_tok = self.bump(); // `class`
        let name = match &self.peek().kind {
            TokKind::Ident(s) if !is_keyword(s) => s.clone(),
            _ => return Err(()),
        };
        self.bump();

        // Optional PEP 695 type parameters `[T]`
        if self.is_punct("[") {
            self.skip_balanced("[", "]")?;
        }
        // Optional base classes `(...)`
        if self.is_punct("(") {
            self.skip_balanced("(", ")")?;
        }
        if !self.is_punct(":") {
            return Err(());
        }
        self.bump(); // consume `:`

        let tag_pos = if collect {
            let pos = self.tags.len();
            self.tags.push(ExtractedTag {
                name,
                line: start_tok.line,
                kind: "class",
                signature: String::new(),
                indent,
            });
            Some(pos)
        } else {
            None
        };

        let (end_line, end_col) = self.parse_suite(indent + 1, collect)?;
        if let Some(pos) = tag_pos {
            self.tags[pos].signature =
                self.signature(start_tok.line, start_tok.start_col, end_line, end_col);
        }
        Ok(())
    }

    fn parse_compound_other(&mut self) -> Result<(), ()> {
        let kw = match &self.peek().kind {
            TokKind::Ident(s) => s.clone(),
            _ => return Err(()),
        };
        self.bump();
        self.consume_header_to_colon(kw == "try")?;
        self.parse_suite(1, false)?;

        // Consume chained clauses (`elif`/`else`, `except`/`finally`)
        loop {
            match &self.peek().kind {
                TokKind::Ident(next_kw)
                    if kw == "if" && (next_kw == "elif" || next_kw == "else") =>
                {
                    let is_else = next_kw == "else";
                    self.bump();
                    self.consume_header_to_colon(is_else)?;
                    self.parse_suite(1, false)?;
                    if is_else {
                        break;
                    }
                }
                TokKind::Ident(next_kw) if (kw == "for" || kw == "while") && next_kw == "else" => {
                    self.bump();
                    self.consume_header_to_colon(true)?;
                    self.parse_suite(1, false)?;
                    break;
                }
                TokKind::Ident(next_kw)
                    if kw == "try"
                        && (next_kw == "except" || next_kw == "else" || next_kw == "finally") =>
                {
                    let is_finally = next_kw == "finally";
                    self.bump();
                    self.consume_header_to_colon(true)?;
                    self.parse_suite(1, false)?;
                    if is_finally {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn looks_like_match_stmt(&self) -> bool {
        // Soft keyword `match`: check whether the line ends with `:` at depth 0
        // and isn't an assignment/call/etc.
        let mut i = self.idx + 1;
        let mut depth = 0usize;
        let mut saw_token = false;
        while i < self.tokens.len() {
            match self.tokens[i].kind {
                TokKind::Newline | TokKind::Eof => return false,
                TokKind::Punct("(" | "[" | "{") => {
                    depth += 1;
                    saw_token = true;
                }
                TokKind::Punct(")" | "]" | "}") => {
                    depth = depth.saturating_sub(1);
                    saw_token = true;
                }
                TokKind::Punct(":") if depth == 0 => return saw_token,
                TokKind::Punct("=" | "+=" | "-=" | "*=" | "/=") if depth == 0 => return false,
                _ => saw_token = true,
            }
            i += 1;
        }
        false
    }

    fn parse_match_stmt(&mut self) -> Result<(), ()> {
        self.bump(); // `match`
        self.consume_header_to_colon(false)?;
        if !matches!(self.peek().kind, TokKind::Newline) {
            return Err(());
        }
        self.bump();
        if !matches!(self.peek().kind, TokKind::Indent) {
            return Err(());
        }
        self.bump();
        let mut had_case = false;
        while !matches!(self.peek().kind, TokKind::Dedent | TokKind::Eof) {
            if matches!(self.peek().kind, TokKind::Newline) {
                self.bump();
                continue;
            }
            if !self.is_ident_val("case") {
                return Err(());
            }
            self.bump();
            self.consume_header_to_colon(false)?;
            self.parse_suite(1, false)?;
            had_case = true;
        }
        if !had_case || !matches!(self.peek().kind, TokKind::Dedent) {
            return Err(());
        }
        self.bump();
        Ok(())
    }

    fn consume_header_to_colon(&mut self, allow_empty: bool) -> Result<(), ()> {
        let mut had_expr = false;
        let mut depth = 0usize;
        while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
            if depth == 0 && self.is_punct(":") {
                if !allow_empty && !had_expr {
                    return Err(());
                }
                self.bump();
                return Ok(());
            }
            match self.peek().kind {
                TokKind::Punct("(" | "[" | "{") => depth += 1,
                TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                _ => {}
            }
            had_expr = true;
            self.bump();
        }
        Err(())
    }

    fn skip_balanced(&mut self, open: &str, close: &str) -> Result<(), ()> {
        if !self.is_punct(open) {
            return Err(());
        }
        self.bump();
        let mut depth = 1usize;
        while depth > 0 {
            if matches!(self.peek().kind, TokKind::Eof) {
                return Err(());
            }
            if self.is_punct(open) {
                depth += 1;
            } else if self.is_punct(close) {
                depth -= 1;
            }
            self.bump();
        }
        Ok(())
    }

    /// Parse a suite (either inline simple_stmts on the same line OR `Newline Indent stmts+ Dedent`).
    /// Returns `(end_line, end_col)` of the suite's last statement token.
    fn parse_suite(&mut self, body_indent: usize, collect: bool) -> Result<(usize, usize), ()> {
        if matches!(self.peek().kind, TokKind::Newline) {
            self.bump();
            if !matches!(self.peek().kind, TokKind::Indent) {
                return Err(());
            }
            self.bump();
            let mut had_stmt = false;
            let mut last_end = (self.peek().end_line, self.peek().end_col);
            while !matches!(self.peek().kind, TokKind::Dedent | TokKind::Eof) {
                self.parse_stmt(body_indent, collect)?;
                had_stmt = true;
                if self.idx > 0 {
                    let prev = &self.tokens[self.idx - 1];
                    last_end = (prev.end_line, prev.end_col);
                }
            }
            if !had_stmt || !matches!(self.peek().kind, TokKind::Dedent) {
                return Err(());
            }
            self.bump();
            Ok(last_end)
        } else {
            // Single-line simple statement suite (e.g., `def f(): return 1`).
            self.parse_simple_stmt_line_end(body_indent, false)
        }
    }

    fn parse_simple_stmt_line(&mut self, indent: usize, collect: bool) -> Result<(), ()> {
        let _ = self.parse_simple_stmt_line_end(indent, collect)?;
        Ok(())
    }

    /// Parse one or more `;`-separated simple statements until `Newline`/`Eof`.
    /// Returns `(end_line, end_col)` of the last non-`;` token.
    fn parse_simple_stmt_line_end(
        &mut self,
        indent: usize,
        collect: bool,
    ) -> Result<(usize, usize), ()> {
        let mut last_end = (0usize, 0usize);
        let mut stmt_count = 0usize;
        loop {
            if matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                break;
            }
            // Compound keywords cannot appear inside a simple statement line.
            if let TokKind::Ident(kw) = &self.peek().kind {
                if matches!(
                    kw.as_str(),
                    "def"
                        | "class"
                        | "if"
                        | "elif"
                        | "else"
                        | "for"
                        | "while"
                        | "with"
                        | "try"
                        | "except"
                        | "finally"
                        | "async"
                ) {
                    return Err(());
                }
            }
            let start = self.idx;
            let mut depth = 0usize;
            while !matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                if depth == 0 && self.is_punct(";") {
                    break;
                }
                match self.peek().kind {
                    TokKind::Punct("(" | "[" | "{") => depth += 1,
                    TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                    _ => {}
                }
                self.bump();
            }
            let end = self.idx;
            if end == start {
                return Err(());
            }
            Self::validate_simple_stmt(&self.tokens[start..end])?;
            let last_tok = &self.tokens[end - 1];
            last_end = (last_tok.end_line, last_tok.end_col);
            stmt_count += 1;

            if collect && indent == 0 {
                self.maybe_collect_top_level_assign(start, end);
            }

            if self.is_punct(";") {
                self.bump();
                if matches!(self.peek().kind, TokKind::Newline | TokKind::Eof) {
                    break;
                }
            } else {
                break;
            }
        }
        if stmt_count == 0 {
            return Err(());
        }
        if matches!(self.peek().kind, TokKind::Newline) {
            self.bump();
        }
        Ok(last_end)
    }

    fn validate_simple_stmt(toks: &[Token]) -> Result<(), ()> {
        if toks.is_empty() {
            return Err(());
        }
        // Reject stray top-level `:` unless it's part of a valid type annotation, slice, or lambda.
        let mut depth = 0usize;
        let mut saw_lambda = false;
        let mut saw_colon = false;
        for (i, tok) in toks.iter().enumerate() {
            match &tok.kind {
                TokKind::Punct("(" | "[" | "{") => depth += 1,
                TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                TokKind::Ident(s) if depth == 0 && s == "lambda" => saw_lambda = true,
                TokKind::Punct(":") if depth == 0 => {
                    if !saw_lambda {
                        // Valid only in `AnnAssign` where LHS is target and RHS has type expr
                        if i == 0 || i + 1 >= toks.len() || saw_colon {
                            return Err(());
                        }
                        saw_colon = true;
                    }
                }
                TokKind::Punct("=") if depth == 0 && (i == 0 || i + 1 >= toks.len()) => {
                    return Err(());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn maybe_collect_top_level_assign(&mut self, start: usize, end: usize) {
        // Split on top-level `=` tokens. Must have at least one `=` and NO top-level `:`
        // before the first `=` (which would make it an `AnnAssign`, not `Assign`).
        let toks = &self.tokens[start..end];
        let mut depth = 0usize;
        let mut eq_positions = Vec::new();
        for (i, tok) in toks.iter().enumerate() {
            match tok.kind {
                TokKind::Punct("(" | "[" | "{") => depth += 1,
                TokKind::Punct(")" | "]" | "}") => depth = depth.saturating_sub(1),
                TokKind::Punct(":") if depth == 0 && eq_positions.is_empty() => {
                    // Annotated assignment (`FOO: int = 1`), not `ast.Assign`.
                    return;
                }
                TokKind::Punct("=") if depth == 0 => eq_positions.push(i),
                _ => {}
            }
        }
        if eq_positions.is_empty() {
            return;
        }
        let first_line = toks[0].line;
        let first_col = toks[0].start_col;
        let last_line = toks[toks.len() - 1].end_line;
        let last_col = toks[toks.len() - 1].end_col;

        let mut names = Vec::new();
        let mut seg_start = 0usize;
        for eq_pos in eq_positions {
            let lhs = &toks[seg_start..eq_pos];
            if lhs.len() == 1 {
                if let TokKind::Ident(name) = &lhs[0].kind {
                    if !is_keyword(name)
                        && !name.starts_with('_')
                        && name.chars().count() >= 3
                        && is_python_upper(name)
                    {
                        names.push(name.clone());
                    }
                }
            }
            seg_start = eq_pos + 1;
        }
        if names.is_empty() {
            return;
        }
        let sig = self.signature(first_line, first_col, last_line, last_col);
        for name in names {
            self.tags.push(ExtractedTag {
                name,
                line: first_line,
                kind: "var",
                signature: sig.clone(),
                indent: 0,
            });
        }
    }
}

/// Extract Python definition tags matching `lib/repo_map/outline._extract_python_tags`.
pub fn extract_python_tags(source: &str) -> Vec<ExtractedTag> {
    let Ok(tokens) = Lexer::new(source).tokenize() else {
        return Vec::new();
    };
    let mut parser = Parser::new(source, tokens);
    if parser.parse_module().is_err() {
        return Vec::new();
    }
    parser.tags
}
