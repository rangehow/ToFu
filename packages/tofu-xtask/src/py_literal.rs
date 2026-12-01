//! Minimal zero-dependency Python tokenizer and literal expression parser.
//!
//! Used by contract renderers whose authority lives in literal declarations
//! inside retained Python modules (without executing Python).

use std::collections::BTreeMap;

/// A parsed Python literal/expression value.
#[derive(Clone, Debug, PartialEq)]
pub enum PyValue {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    /// List, tuple, or set (order preserved).
    Seq(Vec<PyValue>),
    /// Dict preserving insertion order of (key, value) pairs.
    Dict(Vec<(PyValue, PyValue)>),
    /// Dotted identifier reference (e.g. `ExecutionPhase.COMPLETED` or `re.IGNORECASE`).
    Name(String),
    /// Function call (e.g. `frozenset(...)`, `re.compile(...)`, `Field(default=...)`).
    Call {
        func: String,
        args: Vec<PyValue>,
        kwargs: Vec<(String, PyValue)>,
    },
    /// Subscript (e.g. `Literal["read", "write"]`).
    Subscript {
        target: String,
        items: Vec<PyValue>,
    },
}

impl PyValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PyValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            PyValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            PyValue::Float(f) => Some(*f),
            PyValue::Int(n) => Some(*n as f64),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            PyValue::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_seq(&self) -> Option<&[PyValue]> {
        match self {
            PyValue::Seq(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(PyValue, PyValue)]> {
        match self {
            PyValue::Dict(pairs) => Some(pairs),
            _ => None,
        }
    }

    /// Unwrap `frozenset({...})` / `frozenset([...])` or a bare seq/set.
    pub fn as_string_list(&self) -> Result<Vec<String>, String> {
        let items = match self {
            PyValue::Seq(items) => items.as_slice(),
            PyValue::Call { func, args, .. } if func == "frozenset" && args.len() == 1 => {
                args[0].as_seq().ok_or_else(|| {
                    format!("expected sequence inside frozenset(), got {:?}", args[0])
                })?
            }
            other => return Err(format!("expected string sequence, got {other:?}")),
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(
                item.as_str()
                    .ok_or_else(|| format!("expected string element, got {item:?}"))?
                    .to_string(),
            );
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Dot,
    Eq,
    Star,
    Minus,
    Plus,
    Pipe,
}

fn unescape_str(raw: &str, raw_prefix: bool) -> Result<String, String> {
    if raw_prefix {
        return Ok(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            out.push('\\');
            break;
        };
        match esc {
            '\n' => {}
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            'x' => {
                let hex: String = chars.by_ref().take(2).collect();
                let code = u32::from_str_radix(&hex, 16)
                    .map_err(|_| format!("invalid \\x escape: {hex:?}"))?;
                out.push(char::from_u32(code).ok_or("invalid unicode scalar")?);
            }
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                let code = u32::from_str_radix(&hex, 16)
                    .map_err(|_| format!("invalid \\u escape: {hex:?}"))?;
                out.push(char::from_u32(code).ok_or("invalid unicode scalar")?);
            }
            'U' => {
                let hex: String = chars.by_ref().take(8).collect();
                let code = u32::from_str_radix(&hex, 16)
                    .map_err(|_| format!("invalid \\U escape: {hex:?}"))?;
                out.push(char::from_u32(code).ok_or("invalid unicode scalar")?);
            }
            '0'..='7' => {
                let mut oct = String::new();
                oct.push(esc);
                for _ in 0..2 {
                    if matches!(chars.peek(), Some('0'..='7')) {
                        oct.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
                let code = u32::from_str_radix(&oct, 8)
                    .map_err(|_| format!("invalid octal escape: {oct:?}"))?;
                out.push(char::from_u32(code).ok_or("invalid unicode scalar")?);
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Ok(out)
}

fn unescape_bytes(raw: &str, raw_prefix: bool) -> Result<Vec<u8>, String> {
    if raw_prefix {
        return Ok(raw.as_bytes().to_vec());
    }
    let mut out = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            out.push(b'\\');
            break;
        }
        match bytes[i] {
            b'\n' => i += 1,
            b'\\' => {
                out.push(b'\\');
                i += 1;
            }
            b'\'' => {
                out.push(b'\'');
                i += 1;
            }
            b'"' => {
                out.push(b'"');
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'x' => {
                let hex = std::str::from_utf8(bytes.get(i + 1..i + 3).ok_or("truncated \\x")?)
                    .map_err(|_| "invalid utf8 in \\x")?;
                let val = u8::from_str_radix(hex, 16)
                    .map_err(|_| format!("invalid \\x byte escape: {hex:?}"))?;
                out.push(val);
                i += 3;
            }
            b'0'..=b'7' => {
                let mut val = (bytes[i] - b'0') as u16;
                i += 1;
                for _ in 0..2 {
                    if i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                        val = val * 8 + (bytes[i] - b'0') as u16;
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push((val & 0xff) as u8);
            }
            other => {
                out.push(b'\\');
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn tokenize_expr(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b'\\' {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Check string/bytes literal (possibly prefixed with r, b, u, rb, br)
        let prefix_start = i;
        let mut raw_prefix = false;
        let mut bytes_prefix = false;
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b'r' | b'R' | b'b' | b'B' | b'u' | b'U') {
            if matches!(bytes[j], b'r' | b'R') {
                raw_prefix = true;
            }
            if matches!(bytes[j], b'b' | b'B') {
                bytes_prefix = true;
            }
            j += 1;
        }
        if j < bytes.len() && (bytes[j] == b'\'' || bytes[j] == b'"') && j - prefix_start <= 2 {
            let quote = bytes[j];
            let triple = j + 2 < bytes.len() && bytes[j + 1] == quote && bytes[j + 2] == quote;
            let content_start = if triple { j + 3 } else { j + 1 };
            let mut k = content_start;
            let content_end;
            loop {
                if k >= bytes.len() {
                    return Err("unterminated Python string literal".into());
                }
                if bytes[k] == b'\\' {
                    k += 2;
                    continue;
                }
                if triple {
                    if k + 2 < bytes.len()
                        && bytes[k] == quote
                        && bytes[k + 1] == quote
                        && bytes[k + 2] == quote
                    {
                        content_end = k;
                        k += 3;
                        break;
                    }
                } else if bytes[k] == quote {
                    content_end = k;
                    k += 1;
                    break;
                }
                k += 1;
            }
            let inner = &src[content_start..content_end];
            if bytes_prefix {
                let mut decoded = unescape_bytes(inner, raw_prefix)?;
                if let Some(Tok::Bytes(prev)) = tokens.last_mut() {
                    prev.append(&mut decoded);
                } else {
                    tokens.push(Tok::Bytes(decoded));
                }
            } else {
                let decoded = unescape_str(inner, raw_prefix)?;
                if let Some(Tok::Str(prev)) = tokens.last_mut() {
                    prev.push_str(&decoded);
                } else {
                    tokens.push(Tok::Str(decoded));
                }
            }
            i = k;
            continue;
        }

        // Number
        if b.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            if b == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
                i += 2;
                while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
                let cleaned: String = src[start + 2..i].chars().filter(|&c| c != '_').collect();
                let n = i64::from_str_radix(&cleaned, 16)
                    .map_err(|_| format!("invalid hex int: {}", &src[start..i]))?;
                tokens.push(Tok::Int(n));
                continue;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' && (i + 1 >= bytes.len() || bytes[i + 1] != b'.')
            {
                is_float = true;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                is_float = true;
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            let cleaned: String = src[start..i].chars().filter(|&c| c != '_').collect();
            if is_float {
                let f: f64 = cleaned
                    .parse()
                    .map_err(|_| format!("invalid float: {cleaned:?}"))?;
                tokens.push(Tok::Float(f));
            } else {
                let n: i64 = cleaned
                    .parse()
                    .map_err(|_| format!("invalid int: {cleaned:?}"))?;
                tokens.push(Tok::Int(n));
            }
            continue;
        }

        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Tok::Ident(src[start..i].to_string()));
            continue;
        }

        let tok = match b {
            b'(' => Tok::LParen,
            b')' => Tok::RParen,
            b'[' => Tok::LBracket,
            b']' => Tok::RBracket,
            b'{' => Tok::LBrace,
            b'}' => Tok::RBrace,
            b',' => Tok::Comma,
            b':' => Tok::Colon,
            b'.' => Tok::Dot,
            b'=' => Tok::Eq,
            b'*' => Tok::Star,
            b'-' => Tok::Minus,
            b'+' => Tok::Plus,
            b'|' => Tok::Pipe,
            other => {
                return Err(format!(
                    "unexpected character {:?} in Python expression",
                    other as char
                ));
            }
        };
        tokens.push(tok);
        i += 1;
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn parse_expr(&mut self) -> Result<PyValue, String> {
        let mut left = self.parse_mul()?;
        while matches!(self.peek(), Some(Tok::Pipe | Tok::Plus)) {
            let op = self.next().unwrap();
            let right = self.parse_mul()?;
            match (op, &left, &right) {
                (Tok::Plus, PyValue::Str(a), PyValue::Str(b)) => {
                    left = PyValue::Str(format!("{a}{b}"));
                }
                (Tok::Plus, PyValue::Int(a), PyValue::Int(b)) => {
                    left = PyValue::Int(a + b);
                }
                (Tok::Pipe, PyValue::Name(a), PyValue::Name(b)) => {
                    left = PyValue::Name(format!("{a}|{b}"));
                }
                (Tok::Pipe, PyValue::Seq(a), PyValue::Seq(b)) => {
                    let mut merged = a.clone();
                    merged.extend(b.iter().cloned());
                    left = PyValue::Seq(merged);
                }
                (op, a, b) => {
                    return Err(format!("unsupported binary op {op:?} on {a:?} and {b:?}"));
                }
            }
        }
        Ok(left)
    }

    fn parse_mul(&mut self) -> Result<PyValue, String> {
        let mut left = self.parse_unary()?;
        while matches!(self.peek(), Some(Tok::Star)) {
            self.next();
            let right = self.parse_unary()?;
            match (&left, &right) {
                (PyValue::Int(a), PyValue::Int(b)) => left = PyValue::Int(a * b),
                (a, b) => return Err(format!("unsupported * on {a:?} and {b:?}")),
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<PyValue, String> {
        if matches!(self.peek(), Some(Tok::Minus)) {
            self.next();
            return match self.parse_unary()? {
                PyValue::Int(n) => Ok(PyValue::Int(-n)),
                PyValue::Float(f) => Ok(PyValue::Float(-f)),
                other => Err(format!("unsupported unary - on {other:?}")),
            };
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<PyValue, String> {
        let Some(tok) = self.next() else {
            return Err("unexpected end of Python expression".into());
        };
        match tok {
            Tok::Int(n) => Ok(PyValue::Int(n)),
            Tok::Float(f) => Ok(PyValue::Float(f)),
            Tok::Str(s) => Ok(PyValue::Str(s)),
            Tok::Bytes(b) => Ok(PyValue::Bytes(b)),
            Tok::Ident(mut name) => {
                while matches!(self.peek(), Some(Tok::Dot)) {
                    self.next();
                    match self.next() {
                        Some(Tok::Ident(attr)) => {
                            name.push('.');
                            name.push_str(&attr);
                        }
                        other => {
                            return Err(format!("expected attribute after '.', got {other:?}"))
                        }
                    }
                }
                match self.peek() {
                    Some(Tok::LParen) => {
                        self.next();
                        let mut args = Vec::new();
                        let mut kwargs = Vec::new();
                        while !matches!(self.peek(), Some(Tok::RParen) | None) {
                            if matches!(self.peek(), Some(Tok::Ident(_)))
                                && matches!(self.tokens.get(self.pos + 1), Some(Tok::Eq))
                            {
                                let Some(Tok::Ident(k)) = self.next() else {
                                    unreachable!();
                                };
                                self.next(); // '='
                                let v = self.parse_expr()?;
                                kwargs.push((k, v));
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                        if !matches!(self.next(), Some(Tok::RParen)) {
                            return Err(format!("unterminated call to {name}"));
                        }
                        Ok(PyValue::Call {
                            func: name,
                            args,
                            kwargs,
                        })
                    }
                    Some(Tok::LBracket) => {
                        self.next();
                        let mut items = Vec::new();
                        while !matches!(self.peek(), Some(Tok::RBracket) | None) {
                            items.push(self.parse_expr()?);
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                        if !matches!(self.next(), Some(Tok::RBracket)) {
                            return Err(format!("unterminated subscript on {name}"));
                        }
                        Ok(PyValue::Subscript {
                            target: name,
                            items,
                        })
                    }
                    _ => match name.as_str() {
                        "True" => Ok(PyValue::Bool(true)),
                        "False" => Ok(PyValue::Bool(false)),
                        "None" => Ok(PyValue::None),
                        _ => Ok(PyValue::Name(name)),
                    },
                }
            }
            Tok::LParen => {
                if matches!(self.peek(), Some(Tok::RParen)) {
                    self.next();
                    return Ok(PyValue::Seq(Vec::new()));
                }
                let first = self.parse_expr()?;
                if matches!(self.peek(), Some(Tok::Comma)) {
                    let mut items = vec![first];
                    while matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                        if matches!(self.peek(), Some(Tok::RParen)) {
                            break;
                        }
                        items.push(self.parse_expr()?);
                    }
                    if !matches!(self.next(), Some(Tok::RParen)) {
                        return Err("unterminated tuple".into());
                    }
                    Ok(PyValue::Seq(items))
                } else {
                    if !matches!(self.next(), Some(Tok::RParen)) {
                        return Err("unterminated parenthesized expression".into());
                    }
                    Ok(first)
                }
            }
            Tok::LBracket => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Some(Tok::RBracket) | None) {
                    items.push(self.parse_expr()?);
                    if matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                if !matches!(self.next(), Some(Tok::RBracket)) {
                    return Err("unterminated list".into());
                }
                Ok(PyValue::Seq(items))
            }
            Tok::LBrace => {
                if matches!(self.peek(), Some(Tok::RBrace)) {
                    self.next();
                    return Ok(PyValue::Dict(Vec::new()));
                }
                let first = self.parse_expr()?;
                if matches!(self.peek(), Some(Tok::Colon)) {
                    self.next();
                    let val = self.parse_expr()?;
                    let mut pairs = vec![(first, val)];
                    while matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                        if matches!(self.peek(), Some(Tok::RBrace)) {
                            break;
                        }
                        let k = self.parse_expr()?;
                        if !matches!(self.next(), Some(Tok::Colon)) {
                            return Err("expected ':' in dict literal".into());
                        }
                        let v = self.parse_expr()?;
                        pairs.push((k, v));
                    }
                    if !matches!(self.next(), Some(Tok::RBrace)) {
                        return Err("unterminated dict".into());
                    }
                    Ok(PyValue::Dict(pairs))
                } else {
                    let mut items = vec![first];
                    while matches!(self.peek(), Some(Tok::Comma)) {
                        self.next();
                        if matches!(self.peek(), Some(Tok::RBrace)) {
                            break;
                        }
                        items.push(self.parse_expr()?);
                    }
                    if !matches!(self.next(), Some(Tok::RBrace)) {
                        return Err("unterminated set".into());
                    }
                    Ok(PyValue::Seq(items))
                }
            }
            other => Err(format!("unexpected token {other:?} in Python expression")),
        }
    }
}

pub fn parse_expr(src: &str) -> Result<PyValue, String> {
    let tokens = tokenize_expr(src)?;
    let mut parser = Parser { tokens, pos: 0 };
    let val = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        return Err(format!(
            "trailing tokens in Python expression: {:?}",
            &parser.tokens[parser.pos..]
        ));
    }
    Ok(val)
}

/// Extract the balanced RHS slice of a Python assignment starting right after `=`.
/// Stops at the first unbracketed newline (outside string literals and `()[]{}`).
fn extract_rhs(src: &str, start: usize) -> &str {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut depth: i32 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let quote = b;
            let triple = i + 2 < bytes.len() && bytes[i + 1] == quote && bytes[i + 2] == quote;
            i += if triple { 3 } else { 1 };
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if triple {
                    if i + 2 < bytes.len()
                        && bytes[i] == quote
                        && bytes[i + 1] == quote
                        && bytes[i + 2] == quote
                    {
                        i += 3;
                        break;
                    }
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            b'\\' if i + 1 < bytes.len() && bytes[i + 1] == b'\n' => {
                i += 2;
                continue;
            }
            b'\n' if depth == 0 => return &src[start..i],
            _ => {}
        }
        i += 1;
    }
    &src[start..]
}

/// Return byte offsets of every logical line start (skipping lines inside triple-quoted strings).
fn line_starts_outside_strings(src: &str) -> Vec<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut lines = Vec::new();
    let mut i = 0;
    let mut line_start = 0;
    let mut in_triple: Option<u8> = None;
    let mut depth: i32 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_triple {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                in_triple = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let q = b;
            if i + 2 < bytes.len() && bytes[i + 1] == q && bytes[i + 2] == q {
                in_triple = Some(q);
                i += 3;
                continue;
            }
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            b'\n' if depth == 0 => {
                lines.push((line_start, i));
                line_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if line_start < bytes.len() {
        lines.push((line_start, bytes.len()));
    }
    lines
}

/// Find the RHS raw text of a top-level (indent == `target_indent`) assignment `NAME [= | : Type =] RHS`.
pub fn find_assign_rhs<'a>(src: &'a str, name: &str, target_indent: usize) -> Option<&'a str> {
    for (line_start, line_end) in line_starts_outside_strings(src) {
        let line = &src[line_start..line_end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent != target_indent {
            continue;
        }
        let trimmed = &line[indent..];
        let Some(rest) = trimmed.strip_prefix(name) else {
            continue;
        };
        // Next byte must NOT be identifier char
        if rest
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let rest_offset = line_start + indent + name.len();
        let bytes = src.as_bytes();
        let mut p = rest_offset;
        while p < bytes.len() && bytes[p] == b' ' {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b':' {
            // Annotated assignment: scan to top-level `=` before newline
            p += 1;
            let mut bracket_depth = 0i32;
            while p < bytes.len() && bytes[p] != b'\n' {
                match bytes[p] {
                    b'[' | b'(' | b'{' => bracket_depth += 1,
                    b']' | b')' | b'}' => bracket_depth -= 1,
                    b'=' if bracket_depth == 0 && bytes.get(p + 1) != Some(&b'=') => {
                        return Some(extract_rhs(src, p + 1).trim());
                    }
                    _ => {}
                }
                p += 1;
            }
            continue;
        }
        if p < bytes.len() && bytes[p] == b'=' && bytes.get(p + 1) != Some(&b'=') {
            return Some(extract_rhs(src, p + 1).trim());
        }
    }
    None
}

pub fn parse_top_level_assign(src: &str, name: &str) -> Result<PyValue, String> {
    let rhs = find_assign_rhs(src, name, 0)
        .ok_or_else(|| format!("missing top-level assignment {name:?}"))?;
    parse_expr(rhs).map_err(|e| format!("{name}: {e}"))
}

/// Extract all top-level literal assignments (ignoring non-literal ones).
pub fn parse_all_top_level_literals(src: &str) -> BTreeMap<String, PyValue> {
    let mut map = BTreeMap::new();
    for (line_start, line_end) in line_starts_outside_strings(src) {
        let line = &src[line_start..line_end];
        if line.starts_with(' ') || line.starts_with('\t') || line.starts_with('#') {
            continue;
        }
        let first_ident_end = line
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_')
            .count();
        if first_ident_end == 0 {
            continue;
        }
        let name = &line[..first_ident_end];
        if matches!(
            name,
            "class" | "def" | "import" | "from" | "if" | "for" | "while" | "try"
        ) {
            continue;
        }
        let mut p = line_start + first_ident_end;
        let bytes = src.as_bytes();
        while p < bytes.len() && bytes[p] == b' ' {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'=' && bytes.get(p + 1) != Some(&b'=') {
            let rhs = extract_rhs(src, p + 1).trim();
            if let Ok(val) = parse_expr(rhs) {
                map.insert(name.to_string(), val);
            }
        }
    }
    map
}

/// Extract the source slice of a top-level `class <name>...:` body (dedented by 4 spaces? No, raw slice).
pub fn find_block_body<'a>(
    src: &'a str,
    header_prefix: &str,
    target_indent: usize,
) -> Option<&'a str> {
    let lines = line_starts_outside_strings(src);
    let mut idx = 0;
    while idx < lines.len() {
        let (ls, le) = lines[idx];
        let line = &src[ls..le];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent == target_indent && line[indent..].starts_with(header_prefix) {
            let after_prefix = &line[indent + header_prefix.len()..];
            if !after_prefix
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                let body_start = if idx + 1 < lines.len() {
                    lines[idx + 1].0
                } else {
                    src.len()
                };
                let mut end = src.len();
                for &(ns, ne) in &lines[idx + 1..] {
                    let nl = &src[ns..ne];
                    let trimmed = nl.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let n_indent = nl.bytes().take_while(|&b| b == b' ').count();
                    if n_indent <= target_indent {
                        end = ns;
                        break;
                    }
                }
                return Some(&src[body_start..end]);
            }
        }
        idx += 1;
    }
    None
}

/// Parse all `NAME = literal` entries inside a top-level class body (preserving order).
pub fn parse_class_enum_items(
    src: &str,
    class_name: &str,
) -> Result<Vec<(String, String)>, String> {
    let body = find_block_body(src, &format!("class {class_name}"), 0)
        .ok_or_else(|| format!("missing class {class_name}"))?;
    let mut items = Vec::new();
    for (ls, le) in line_starts_outside_strings(body) {
        let line = &body[ls..le];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent != 4 {
            continue;
        }
        let trimmed = &line[indent..];
        let ident_len = trimmed
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_')
            .count();
        if ident_len == 0 {
            continue;
        }
        let key = &trimmed[..ident_len];
        if matches!(key, "def" | "class" | "if" | "for" | "return") {
            continue;
        }
        let rest = trimmed[ident_len..].trim_start();
        if let Some(after_eq) = rest.strip_prefix('=') {
            if after_eq.starts_with('=') {
                continue;
            }
            let rhs_pos = ls + indent + ident_len + (trimmed.len() - ident_len - rest.len()) + 1;
            let rhs = extract_rhs(body, rhs_pos).trim();
            if let Ok(PyValue::Str(val)) = parse_expr(rhs) {
                items.push((key.to_string(), val));
            }
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_implicit_concat_and_collections() {
        let val = parse_expr(
            "(\n  'hello '\n  'world',\n  frozenset({'a', 'b'}),\n  256 * 1024,\n  b'\\x89PNG',\n)",
        )
        .unwrap();
        let PyValue::Seq(items) = val else {
            panic!("expected seq");
        };
        assert_eq!(items[0], PyValue::Str("hello world".into()));
        assert_eq!(items[2], PyValue::Int(262144));
        assert_eq!(items[3], PyValue::Bytes(vec![0x89, b'P', b'N', b'G']));
    }
}
