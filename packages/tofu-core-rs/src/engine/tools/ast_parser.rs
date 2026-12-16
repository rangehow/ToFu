//! Pure-Rust, `#![forbid(unsafe_code)]`, zero-dependency multi-language
//! lexical + structural AST parser powering `repo_map` and `code_symbols`.
//!
//! Supported languages:
//! - Rust (`.rs`)
//! - TypeScript / JavaScript / TSX / JSX (`.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.mts`, `.cts`)
//! - Python (`.py`, `.pyi`)
//! - Go (`.go`)
//! - C / C++ / Java / Kotlin / C# / Swift (`.c`, `.cc`, `.cpp`, `.cxx`, `.h`, `.hh`, `.hpp`, `.hxx`, `.java`, `.kt`, `.kts`, `.cs`, `.swift`)
//!
//! Design invariants:
//! - Comments, normal/raw/triple-quoted/template strings, char literals, Rust
//!   lifetimes, and JS regex literals are lexed faithfully so embedded text
//!   never creates false symbols, broken brace spans, or spurious PageRank edges.
//! - Zero internal caps or truncation knobs (Principles 3 & 5).

#![forbid(unsafe_code)]

use std::path::Path;

use memchr::memchr_iter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CLikeFlavor {
    CCpp,
    Java,
    Kotlin,
    CSharp,
    Swift,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    TypeScript,
    Python,
    Go,
    CLike(CLikeFlavor),
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        Self::from_ext(ext)
    }

    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Some(Self::TypeScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "cc" | "cpp" | "cxx" | "c++" | "h" | "hh" | "hpp" | "hxx" | "h++" => {
                Some(Self::CLike(CLikeFlavor::CCpp))
            }
            "java" => Some(Self::CLike(CLikeFlavor::Java)),
            "kt" | "kts" => Some(Self::CLike(CLikeFlavor::Kotlin)),
            "cs" => Some(Self::CLike(CLikeFlavor::CSharp)),
            "swift" => Some(Self::CLike(CLikeFlavor::Swift)),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Go => "go",
            Self::CLike(CLikeFlavor::CCpp) => "c_cpp",
            Self::CLike(CLikeFlavor::Java) => "java",
            Self::CLike(CLikeFlavor::Kotlin) => "kotlin",
            Self::CLike(CLikeFlavor::CSharp) => "csharp",
            Self::CLike(CLikeFlavor::Swift) => "swift",
        }
    }

    pub fn same_family(self, other: Self) -> bool {
        match (self, other) {
            (Self::CLike(_), Self::CLike(_)) => true,
            (a, b) => a == b,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Interface,
    Class,
    Impl,
    TypeAlias,
    Const,
    Static,
    Module,
    Namespace,
    Macro,
    Variable,
}

impl SymbolKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Interface => "interface",
            Self::Class => "class",
            Self::Impl => "impl",
            Self::TypeAlias => "type",
            Self::Const => "const",
            Self::Static => "static",
            Self::Module => "mod",
            Self::Namespace => "namespace",
            Self::Macro => "macro",
            Self::Variable => "var",
        }
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Method | Self::Macro)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolNode {
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub visibility: Option<String>,
    pub parent: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub name_line: usize,
    pub name_col: usize,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEdge {
    pub raw_path: String,
    pub imported_names: Vec<String>,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentOccurrence {
    pub name: String,
    pub line: usize,
    pub col: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub is_call: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedFile {
    pub language: Language,
    pub symbols: Vec<SymbolNode>,
    pub imports: Vec<ImportEdge>,
    pub references: Vec<IdentOccurrence>,
}

impl ParsedFile {
    /// Find the identifier token covering 1-based `(line, col)`.
    pub fn ident_at(&self, line: usize, col: usize) -> Option<&IdentOccurrence> {
        let idx = self.references.partition_point(|r| r.line < line);
        for occ in &self.references[idx..] {
            if occ.line > line {
                break;
            }
            let width = occ.name.chars().count().max(1);
            if col >= occ.col && col < occ.col + width {
                return Some(occ);
            }
        }
        // Fallback: if cursor is right on the identifier boundary or line has a single def, check symbol name spans.
        for occ in &self.references[idx..] {
            if occ.line > line {
                break;
            }
            let width = occ.name.chars().count().max(1);
            if col <= occ.col + width && occ.col <= col + 1 {
                return Some(occ);
            }
        }
        None
    }

    /// Return the innermost `SymbolNode` enclosing `byte_offset`, preferring
    /// callable (`Function`/`Method`/`Macro`) scopes over container scopes.
    pub fn enclosing_symbol(&self, byte_offset: usize) -> Option<&SymbolNode> {
        let mut best: Option<&SymbolNode> = None;
        for sym in &self.symbols {
            if byte_offset >= sym.start_byte && byte_offset < sym.end_byte {
                best = match best {
                    None => Some(sym),
                    Some(prev) => {
                        let sym_span = sym.end_byte - sym.start_byte;
                        let prev_span = prev.end_byte - prev.start_byte;
                        if sym_span < prev_span
                            || (sym_span == prev_span
                                && sym.kind.is_callable()
                                && !prev.kind.is_callable())
                        {
                            Some(sym)
                        } else {
                            Some(prev)
                        }
                    }
                };
            }
        }
        best
    }

    /// Return the innermost `SymbolNode` covering 1-based `line`.
    pub fn symbol_at_line(&self, line: usize) -> Option<&SymbolNode> {
        let mut best: Option<&SymbolNode> = None;
        for sym in &self.symbols {
            if line >= sym.start_line && line <= sym.end_line {
                best = match best {
                    None => Some(sym),
                    Some(prev) => {
                        let sym_span = sym.end_line - sym.start_line;
                        let prev_span = prev.end_line - prev.start_line;
                        if sym_span < prev_span
                            || (sym_span == prev_span
                                && sym.kind.is_callable()
                                && !prev.kind.is_callable())
                        {
                            Some(sym)
                        } else {
                            Some(prev)
                        }
                    }
                };
            }
        }
        best
    }
}

/// Extract contiguous doc-comment lines immediately preceding `start_line` (1-based),
/// plus Python triple-quoted docstrings right after a `def`/`class` header.
pub fn extract_doc_comment(source: &str, start_line: usize, lang: Language) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    if lines.is_empty() || start_line == 0 {
        return None;
    }
    let mut collected = Vec::new();
    if start_line > 1 {
        let mut idx = start_line
            .saturating_sub(2)
            .min(lines.len().saturating_sub(1));
        let mut in_block = false;
        loop {
            let trimmed = lines[idx].trim();
            let keep = match lang {
                Language::Python => trimmed.starts_with('#') || trimmed.starts_with('@'),
                Language::Rust => {
                    if trimmed.starts_with("///")
                        || trimmed.starts_with("//")
                        || trimmed.starts_with("#[")
                    {
                        true
                    } else if trimmed.ends_with("*/") {
                        in_block = true;
                        true
                    } else if in_block {
                        if trimmed.starts_with("/*") {
                            in_block = false;
                        }
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    if trimmed.starts_with("//") || trimmed.starts_with('@') {
                        true
                    } else if trimmed.ends_with("*/") {
                        in_block = true;
                        true
                    } else if in_block {
                        if trimmed.starts_with("/*") {
                            in_block = false;
                        }
                        true
                    } else {
                        false
                    }
                }
            };
            if !keep {
                break;
            }
            collected.push(trimmed.to_owned());
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
        collected.reverse();
    }

    if lang == Language::Python {
        if let Some(doc) = extract_python_docstring(&lines, start_line) {
            collected.push(doc);
        }
    }

    if collected.is_empty() {
        return None;
    }
    Some(collected.join("\n"))
}

fn extract_python_docstring(lines: &[&str], start_line: usize) -> Option<String> {
    // Advance past a potentially multi-line `def`/`class` signature ending in `:`.
    let mut idx = start_line.saturating_sub(1);
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        let code_part = trimmed.split('#').next().unwrap_or("").trim_end();
        idx += 1;
        if code_part.ends_with(':') {
            break;
        }
        if idx > start_line + 16 {
            return None;
        }
    }
    while idx < lines.len() && lines[idx].trim().is_empty() {
        idx += 1;
    }
    let first = lines.get(idx)?.trim();
    let (quote, rest) = if let Some(r) = first
        .strip_prefix("\"\"\"")
        .or_else(|| first.strip_prefix("r\"\"\""))
        .or_else(|| first.strip_prefix("f\"\"\""))
    {
        ("\"\"\"", r)
    } else {
        let r = first
            .strip_prefix("'''")
            .or_else(|| first.strip_prefix("r'''"))
            .or_else(|| first.strip_prefix("f'''"))?;
        ("'''", r)
    };
    if let Some(end_pos) = rest.find(quote) {
        let body = rest[..end_pos].trim();
        return (!body.is_empty()).then(|| body.to_owned());
    }
    let mut parts = Vec::new();
    if !rest.trim().is_empty() {
        parts.push(rest.trim().to_owned());
    }
    idx += 1;
    while idx < lines.len() {
        let t = lines[idx].trim();
        if let Some(end_pos) = t.find(quote) {
            let tail = t[..end_pos].trim();
            if !tail.is_empty() {
                parts.push(tail.to_owned());
            }
            break;
        }
        if !t.is_empty() {
            parts.push(t.to_owned());
        }
        idx += 1;
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Parse source text in `lang` into a structured `ParsedFile`.
pub fn parse_file(source: &str, lang: Language) -> ParsedFile {
    let line_idx = LineIndex::new(source);
    let tokens = lex(source, lang, &line_idx);
    let references = extract_references(source, &tokens, lang);

    let (symbols, imports) = match lang {
        Language::Rust => parse_rust(source, &tokens, &line_idx),
        Language::TypeScript => parse_typescript(source, &tokens, &line_idx),
        Language::Python => parse_python(source, &tokens, &line_idx),
        Language::Go => parse_go(source, &tokens, &line_idx),
        Language::CLike(flavor) => parse_clike(source, &tokens, &line_idx, flavor),
    };

    ParsedFile {
        language: lang,
        symbols,
        imports,
        references,
    }
}

/// Structural/lexical syntax error detected in-process by [`check_syntax`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxDiagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

/// Sub-millisecond in-process lexical & structural syntax gate:
/// - Unclosed block comments (respecting nested comments in Rust/Kotlin/Swift)
/// - Unclosed string, raw string, triple-quoted, template, and char literals
/// - Lexically aware delimiter matching (`()`, `[]`, `{}`) outside strings,
///   comments, lifetimes, and regex literals
/// - Python indentation (`TabError`, unexpected indent, bad dedent, missing
///   indented block after `:`) and missing `:` on compound headers
pub fn check_syntax(source: &str, lang: Language) -> Vec<SyntaxDiagnostic> {
    check_syntax_inner(source, lang, false)
}

/// Convenience wrapper selecting the language (and JSX mode) from `path`.
pub fn check_syntax_for_path(path: &Path, source: &str) -> Vec<SyntaxDiagnostic> {
    let Some(lang) = Language::from_path(path) else {
        return Vec::new();
    };
    let is_jsx = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsx") || ext.eq_ignore_ascii_case("jsx"));
    check_syntax_inner(source, lang, is_jsx)
}

fn check_syntax_inner(source: &str, lang: Language, is_jsx: bool) -> Vec<SyntaxDiagnostic> {
    let line_idx = LineIndex::new(source);
    let mut diags = Vec::new();
    let tokens = match lang {
        Language::Python => lex_python_with_diags(source, &line_idx, Some(&mut diags)),
        _ => lex_brace_lang_with_diags(source, lang, &line_idx, is_jsx, Some(&mut diags)),
    };
    // Skip delimiter/indentation checks if a lexical error (unclosed comment or
    // string) already consumed subsequent tokens, preventing cascading noise.
    if !diags.is_empty() {
        return diags;
    }

    let skip_cpp_delimiters = matches!(lang, Language::CLike(CLikeFlavor::CCpp))
        && tokens.iter().any(|tok| {
            if tok.kind != TokenKind::Preprocessor {
                return false;
            }
            let rest = tok
                .text(source)
                .trim_start()
                .strip_prefix('#')
                .unwrap_or("")
                .trim_start();
            rest.starts_with("else") || rest.starts_with("elif")
        });

    if !skip_cpp_delimiters {
        check_balanced_delimiters(&tokens, is_jsx, &mut diags);
    }
    if diags.is_empty() && matches!(lang, Language::Python) {
        check_python_structure(source, &tokens, &mut diags);
    }
    diags
}

fn matching_closer(open: char) -> char {
    match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => open,
    }
}

fn check_balanced_delimiters(
    tokens: &[Token],
    braces_only: bool,
    diags: &mut Vec<SyntaxDiagnostic>,
) {
    let mut stack: Vec<(char, usize, usize)> = Vec::new();
    for tok in tokens {
        let TokenKind::Punct(ch) = tok.kind else {
            continue;
        };
        if braces_only && ch != '{' && ch != '}' {
            continue;
        }
        match ch {
            '(' | '[' | '{' => stack.push((ch, tok.line, tok.col)),
            ')' | ']' | '}' => {
                if let Some(&(open, open_line, open_col)) = stack.last() {
                    if matching_closer(open) == ch {
                        stack.pop();
                    } else {
                        diags.push(SyntaxDiagnostic {
                            line: tok.line,
                            col: tok.col,
                            message: format!(
                                "mismatched delimiter: expected `{}` (opened at line {open_line}:{open_col}), found `{ch}`",
                                matching_closer(open)
                            ),
                        });
                        if let Some(pos) = stack
                            .iter()
                            .rposition(|&(o, _, _)| matching_closer(o) == ch)
                        {
                            stack.truncate(pos);
                        }
                    }
                } else {
                    diags.push(SyntaxDiagnostic {
                        line: tok.line,
                        col: tok.col,
                        message: format!(
                            "unexpected closing `{ch}` with no matching opening delimiter"
                        ),
                    });
                }
            }
            _ => {}
        }
    }
    for (open, line, col) in stack {
        diags.push(SyntaxDiagnostic {
            line,
            col,
            message: format!(
                "unclosed `{open}` (expected closing `{}`)",
                matching_closer(open)
            ),
        });
    }
}

fn check_python_structure(source: &str, tokens: &[Token], diags: &mut Vec<SyntaxDiagnostic>) {
    let mut indent_stack: Vec<usize> = vec![0];
    let mut expect_indent: Option<(usize, usize)> = None;
    let mut idx = 0usize;

    while idx < tokens.len() {
        let indent = match tokens[idx].kind {
            TokenKind::PyNewline(ind) => {
                idx += 1;
                ind
            }
            _ => 0,
        };
        let line_start = idx;
        while idx < tokens.len() && !matches!(tokens[idx].kind, TokenKind::PyNewline(_)) {
            idx += 1;
        }
        let line_tokens = &tokens[line_start..idx];
        if line_tokens.is_empty() {
            continue;
        }
        let first = line_tokens[0];
        let last = line_tokens[line_tokens.len() - 1];

        if let Some((header_line, header_indent)) = expect_indent.take() {
            if indent <= header_indent {
                diags.push(SyntaxDiagnostic {
                    line: first.line,
                    col: 1,
                    message: format!("expected an indented block after `:` on line {header_line}"),
                });
                while indent_stack.len() > 1 && indent_stack.last().is_some_and(|&top| top > indent)
                {
                    indent_stack.pop();
                }
            } else {
                indent_stack.push(indent);
            }
        } else {
            let top = *indent_stack.last().unwrap_or(&0);
            if indent > top {
                diags.push(SyntaxDiagnostic {
                    line: first.line,
                    col: 1,
                    message: "unexpected indent".to_owned(),
                });
                indent_stack.push(indent);
            } else if indent < top {
                while indent_stack.len() > 1 && indent_stack.last().is_some_and(|&top| top > indent)
                {
                    indent_stack.pop();
                }
                if *indent_stack.last().unwrap_or(&0) != indent {
                    diags.push(SyntaxDiagnostic {
                        line: first.line,
                        col: 1,
                        message: "unindent does not match any outer indentation level".to_owned(),
                    });
                }
            }
        }

        let is_async_compound = first.is_ident(source, "async")
            && line_tokens.get(1).is_some_and(|t| {
                t.kind == TokenKind::Ident && matches!(t.text(source), "def" | "for" | "with")
            });
        let is_hard_compound = is_async_compound
            || (first.kind == TokenKind::Ident
                && matches!(
                    first.text(source),
                    "def"
                        | "class"
                        | "if"
                        | "elif"
                        | "else"
                        | "for"
                        | "while"
                        | "try"
                        | "except"
                        | "finally"
                        | "with"
                ));

        let mut depth: usize = 0;
        let mut has_top_level_colon = false;
        let mut last_is_top_level_colon = false;
        for (pos, tok) in line_tokens.iter().enumerate() {
            match tok.kind {
                TokenKind::Punct('(' | '[' | '{') => depth += 1,
                TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                TokenKind::Punct(':') if depth == 0 => {
                    has_top_level_colon = true;
                    if pos + 1 == line_tokens.len() {
                        last_is_top_level_colon = true;
                    }
                }
                _ => {}
            }
        }

        if is_hard_compound && !has_top_level_colon {
            diags.push(SyntaxDiagnostic {
                line: last.line,
                col: last.col,
                message: format!("missing `:` at end of `{}` header", first.text(source)),
            });
        }
        if last_is_top_level_colon {
            expect_indent = Some((last.line, indent));
        }
    }

    if let Some((header_line, _)) = expect_indent {
        diags.push(SyntaxDiagnostic {
            line: header_line,
            col: 1,
            message: format!("expected an indented block after `:` on line {header_line}"),
        });
    }
}

/// Convenience wrapper to parse by file path extension.
pub fn parse_file_for_path(path: &Path, source: &str) -> Option<ParsedFile> {
    let lang = Language::from_path(path)?;
    Some(parse_file(source, lang))
}

// ── Line Index (SIMD newline scan) ───────────────────────────────────────────

struct LineIndex {
    /// Byte offset of start of each 1-based line (`starts[0] == 0`).
    starts: Vec<usize>,
    total_len: usize,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = Vec::with_capacity(bytes.len() / 32 + 16);
        starts.push(0);
        for pos in memchr_iter(b'\n', bytes) {
            starts.push(pos + 1);
        }
        Self {
            starts,
            total_len: bytes.len(),
        }
    }

    /// 1-based line number for a 0-based byte offset.
    fn line_of(&self, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(self.total_len);
        let idx = self.starts.partition_point(|&s| s <= clamped);
        idx.max(1)
    }

    /// 1-based UTF-8 char column for a 0-based byte offset.
    fn col_of(&self, source: &str, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(source.len());
        let line_one = self.line_of(clamped);
        let line_start = self.starts[line_one - 1];
        let slice = &source[line_start..clamped];
        if slice.is_ascii() {
            (clamped - line_start) + 1
        } else {
            slice.chars().count() + 1
        }
    }
}

// ── Unified Multi-Language Lexer ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Ident,
    StringLit,
    CharLit,
    Number,
    Lifetime,
    Punct(char),
    DoubleColon, // ::
    Arrow,       // ->
    FatArrow,    // =>
    Ellipsis,    // ...
    /// Python logical newline (only emitted outside () [] {}), carrying leading indentation width.
    PyNewline(usize),
    /// C/C++ preprocessor line (`#include ...`).
    Preprocessor,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
    line: usize,
    col: usize,
}

impl Token {
    #[inline]
    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }

    #[inline]
    fn is_ident(&self, source: &str, expected: &str) -> bool {
        self.kind == TokenKind::Ident && &source[self.start..self.end] == expected
    }

    #[inline]
    fn is_punct(&self, c: char) -> bool {
        self.kind == TokenKind::Punct(c)
    }
}

fn is_ident_start(b: u8, lang: Language) -> bool {
    b.is_ascii_alphabetic()
        || b == b'_'
        || (matches!(lang, Language::TypeScript) && b == b'$')
        || b >= 0x80
}

fn is_ident_continue(b: u8, lang: Language) -> bool {
    b.is_ascii_alphanumeric()
        || b == b'_'
        || (matches!(lang, Language::TypeScript) && b == b'$')
        || b >= 0x80
}

fn lex(source: &str, lang: Language, line_idx: &LineIndex) -> Vec<Token> {
    match lang {
        Language::Python => lex_python_with_diags(source, line_idx, None),
        _ => lex_brace_lang_with_diags(source, lang, line_idx, false, None),
    }
}

fn push_diag(
    diags: &mut Option<&mut Vec<SyntaxDiagnostic>>,
    source: &str,
    line_idx: &LineIndex,
    offset: usize,
    message: impl Into<String>,
) {
    if let Some(out) = diags.as_deref_mut() {
        out.push(SyntaxDiagnostic {
            line: line_idx.line_of(offset),
            col: line_idx.col_of(source, offset),
            message: message.into(),
        });
    }
}

fn push_tok(
    tokens: &mut Vec<Token>,
    source: &str,
    line_idx: &LineIndex,
    kind: TokenKind,
    start: usize,
    end: usize,
) {
    let line = line_idx.line_of(start);
    let col = line_idx.col_of(source, start);
    tokens.push(Token {
        kind,
        start,
        end,
        line,
        col,
    });
}

fn lex_brace_lang_with_diags(
    source: &str,
    lang: Language,
    line_idx: &LineIndex,
    is_jsx: bool,
    mut diags: Option<&mut Vec<SyntaxDiagnostic>>,
) -> Vec<Token> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::with_capacity(n / 6 + 16);

    // For JS/TS template literal interpolation `${ ... }`:
    let mut brace_depth: usize = 0;
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut at_line_start = true;

    // Optional hashbang on line 1 (`#!/usr/bin/env ...`)
    if n >= 2 && bytes[0] == b'#' && bytes[1] == b'!' && matches!(lang, Language::TypeScript) {
        while i < n && bytes[i] != b'\n' {
            i += 1;
        }
    }

    while i < n {
        let b = bytes[i];

        // Whitespace
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\n' {
            i += 1;
            at_line_start = true;
            continue;
        }

        // Comments: `//` and `/* ... */`
        if b == b'/' && i + 1 < n {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                let comment_start = i;
                i += 2;
                let nested = matches!(
                    lang,
                    Language::Rust
                        | Language::CLike(CLikeFlavor::Kotlin)
                        | Language::CLike(CLikeFlavor::Swift)
                );
                let mut depth = 1usize;
                while i < n && depth > 0 {
                    if nested && bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if depth > 0 {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        comment_start,
                        "unclosed block comment (`/*` without matching `*/`)",
                    );
                }
                continue;
            }
        }

        // C/C++ preprocessor directive at line start (`#include ...`)
        if b == b'#' && at_line_start && matches!(lang, Language::CLike(CLikeFlavor::CCpp)) {
            let start = i;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n && bytes[i + 1] == b'\n' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\\' && i + 2 < n && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n'
                {
                    i += 3;
                    continue;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::Preprocessor,
                start,
                i,
            );
            continue;
        }

        let was_line_start = at_line_start;
        let _ = was_line_start;
        at_line_start = false;

        // Rust raw strings `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`, byte/c strings `b"..."`, `c"..."`, and raw idents `r#ident`
        if matches!(lang, Language::Rust) {
            if let Some((kind, end_pos, closed)) = try_lex_rust_prefixed(source, i) {
                if !closed {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        i,
                        "unclosed Rust string literal",
                    );
                }
                if kind == TokenKind::Ident {
                    push_tok(&mut tokens, source, line_idx, kind, i + 2, end_pos);
                } else {
                    push_tok(&mut tokens, source, line_idx, kind, i, end_pos);
                }
                i = end_pos;
                continue;
            }
        }

        // C++ raw strings `R"delim(...)delim"`
        if matches!(lang, Language::CLike(CLikeFlavor::CCpp))
            && b == b'R'
            && i + 1 < n
            && bytes[i + 1] == b'"'
        {
            if let Some((end_pos, closed)) = try_lex_cpp_raw_string(bytes, i) {
                if !closed {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        i,
                        "unclosed C++ raw string literal",
                    );
                }
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::StringLit,
                    i,
                    end_pos,
                );
                i = end_pos;
                continue;
            }
        }

        // Java/Kotlin/C#/Swift triple-quoted strings `"""..."""`
        if matches!(
            lang,
            Language::CLike(
                CLikeFlavor::Java | CLikeFlavor::Kotlin | CLikeFlavor::CSharp | CLikeFlavor::Swift
            )
        ) && b == b'"'
            && i + 2 < n
            && bytes[i + 1] == b'"'
            && bytes[i + 2] == b'"'
        {
            let start = i;
            i += 3;
            let mut closed = false;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' && i + 2 < n && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    i += 3;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    start,
                    "unclosed triple-quoted string literal",
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                start,
                i,
            );
            continue;
        }

        // C# verbatim strings `@"..."`
        if matches!(lang, Language::CLike(CLikeFlavor::CSharp))
            && b == b'@'
            && i + 1 < n
            && bytes[i + 1] == b'"'
        {
            let start = i;
            i += 2;
            let mut closed = false;
            while i < n {
                if bytes[i] == b'"' {
                    if i + 1 < n && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    start,
                    "unclosed verbatim string literal",
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                start,
                i,
            );
            continue;
        }

        // Go backtick raw strings `` `...` ``
        if matches!(lang, Language::Go) && b == b'`' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < n && bytes[i] != b'`' {
                i += 1;
            }
            if i < n {
                i += 1;
                closed = true;
            }
            if !closed {
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    start,
                    "unclosed raw string literal",
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                start,
                i,
            );
            continue;
        }

        // JS/TS template literals `` `...${expr}...` ``
        if matches!(lang, Language::TypeScript) && b == b'`' {
            let start = i;
            i += 1;
            let (end_pos, entered_expr, closed) = scan_js_template_chunk(bytes, i);
            if !entered_expr && !closed {
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    start,
                    "unclosed template literal",
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                start,
                end_pos,
            );
            i = end_pos;
            if entered_expr {
                brace_depth += 1;
                template_brace_stack.push(brace_depth);
                // Emit synthetic `{` so token consumers see balanced expression grouping
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::Punct('{'),
                    i.saturating_sub(1),
                    i,
                );
            }
            continue;
        }

        // Double-quoted strings `"..."`
        if b == b'"' {
            let start = i;
            i += 1;
            let multiline_allowed = matches!(lang, Language::Rust);
            let mut closed = false;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    if bytes[i + 1] == b'\r' && i + 2 < n && bytes[i + 2] == b'\n' {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if !multiline_allowed && bytes[i] == b'\n' {
                    // Resilient stop at unescaped newline (prevents JSX stray quote runaway)
                    break;
                }
                i += 1;
            }
            if !closed {
                if is_jsx {
                    // Unclosed quote in JSX prose (e.g. `<div>Say "hi</div>; }`):
                    // do not swallow trailing tokens on the same line.
                    i = start + 1;
                    continue;
                }
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    start,
                    "unclosed string literal",
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                start,
                i,
            );
            continue;
        }

        // Single-quoted strings / char literals / Rust lifetimes
        if b == b'\'' {
            let start = i;
            if matches!(lang, Language::Rust) {
                if let Some((kind, end_pos, closed)) = lex_rust_apostrophe(source, i) {
                    if !closed {
                        push_diag(&mut diags, source, line_idx, start, "unclosed char literal");
                    }
                    push_tok(&mut tokens, source, line_idx, kind, start, end_pos);
                    i = end_pos;
                    continue;
                }
            } else if matches!(lang, Language::TypeScript) {
                // In JSX/TSX text, contractions (`Don't`, `users'`) place an
                // apostrophe immediately after an ASCII alphanumeric byte; JS
                // has no identifier-prefixed single-quoted string literals.
                if is_jsx && start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                    i += 1;
                    continue;
                }
                // JS single-quoted string (cannot cross unescaped newline)
                i += 1;
                let mut closed = false;
                while i < n {
                    if bytes[i] == b'\\' && i + 1 < n {
                        if bytes[i + 1] == b'\r' && i + 2 < n && bytes[i + 2] == b'\n' {
                            i += 3;
                        } else {
                            i += 2;
                        }
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    if is_jsx {
                        // Unclosed prose apostrophe (e.g. `<div>'90s</div>; }`):
                        // backtrack so we never swallow closing braces on the line.
                        i = start + 1;
                        continue;
                    }
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        start,
                        "unclosed string literal",
                    );
                }
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::StringLit,
                    start,
                    i,
                );
                continue;
            } else {
                // C/C++/Java/Go/Kotlin/C#/Swift char/rune literal
                i += 1;
                let mut closed = false;
                while i < n {
                    if bytes[i] == b'\\' && i + 1 < n {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                if !closed && !matches!(lang, Language::CLike(CLikeFlavor::Swift)) {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        start,
                        "unclosed character literal",
                    );
                }
                push_tok(&mut tokens, source, line_idx, TokenKind::CharLit, start, i);
                continue;
            }
        }

        // JS/TS regex literal `/pattern/flags` (strictly same-line & context-gated, never `</tag>`)
        if matches!(lang, Language::TypeScript)
            && b == b'/'
            && js_prev_allows_regex(source, tokens.last())
        {
            if let Some(end_pos) = try_lex_js_regex(bytes, i) {
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::StringLit,
                    i,
                    end_pos,
                );
                i = end_pos;
                continue;
            }
        }

        // Identifiers
        if is_ident_start(b, lang) {
            let start = i;
            let Some(ch) = source[i..].chars().next() else {
                break;
            };
            i += ch.len_utf8();
            while i < n && is_ident_continue(bytes[i], lang) {
                let Some(ch) = source[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
            }
            push_tok(&mut tokens, source, line_idx, TokenKind::Ident, start, i);
            continue;
        }

        // Numbers (including C++14 digit separators like `1'000'000`)
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < n
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'.'
                    || (matches!(lang, Language::CLike(CLikeFlavor::CCpp))
                        && bytes[i] == b'\''
                        && i + 1 < n
                        && bytes[i + 1].is_ascii_alphanumeric()))
            {
                // Avoid eating range `..`
                if bytes[i] == b'.' && i + 1 < n && bytes[i + 1] == b'.' {
                    break;
                }
                i += 1;
            }
            push_tok(&mut tokens, source, line_idx, TokenKind::Number, start, i);
            continue;
        }

        // Multi-char punctuation
        if b == b':' && i + 1 < n && bytes[i + 1] == b':' {
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::DoubleColon,
                i,
                i + 2,
            );
            i += 2;
            continue;
        }
        if b == b'-' && i + 1 < n && bytes[i + 1] == b'>' {
            push_tok(&mut tokens, source, line_idx, TokenKind::Arrow, i, i + 2);
            i += 2;
            continue;
        }
        if b == b'=' && i + 1 < n && bytes[i + 1] == b'>' {
            push_tok(&mut tokens, source, line_idx, TokenKind::FatArrow, i, i + 2);
            i += 2;
            continue;
        }
        if b == b'.' && i + 2 < n && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' {
            push_tok(&mut tokens, source, line_idx, TokenKind::Ellipsis, i, i + 3);
            i += 3;
            continue;
        }

        // Track `{` / `}` for JS template literal interpolation
        if b == b'{' {
            brace_depth += 1;
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::Punct('{'),
                i,
                i + 1,
            );
            i += 1;
            continue;
        }
        if b == b'}' {
            let closes_template = matches!(lang, Language::TypeScript)
                && template_brace_stack.last().copied() == Some(brace_depth);
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::Punct('}'),
                i,
                i + 1,
            );
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            if closes_template {
                template_brace_stack.pop();
                let seg_start = i;
                let (end_pos, entered_expr, closed) = scan_js_template_chunk(bytes, i);
                if !entered_expr && !closed {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        seg_start,
                        "unclosed template literal",
                    );
                }
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::StringLit,
                    seg_start,
                    end_pos,
                );
                i = end_pos;
                if entered_expr {
                    brace_depth += 1;
                    template_brace_stack.push(brace_depth);
                    push_tok(
                        &mut tokens,
                        source,
                        line_idx,
                        TokenKind::Punct('{'),
                        i.saturating_sub(1),
                        i,
                    );
                }
            }
            continue;
        }

        // Single ASCII punctuation
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        let next_i = i + ch.len_utf8();
        push_tok(
            &mut tokens,
            source,
            line_idx,
            TokenKind::Punct(ch),
            i,
            next_i,
        );
        i = next_i;
    }

    tokens
}

fn try_lex_rust_prefixed(source: &str, i: usize) -> Option<(TokenKind, usize, bool)> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let b = bytes[i];

    // Check raw string prefixes: `r`, `br`, `cr`
    let raw_prefix_len = if b == b'r' {
        Some(1)
    } else if (b == b'b' || b == b'c') && i + 1 < n && bytes[i + 1] == b'r' {
        Some(2)
    } else {
        None
    };

    if let Some(plen) = raw_prefix_len {
        let mut j = i + plen;
        let mut hashes = 0usize;
        while j < n && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n && bytes[j] == b'"' {
            // Raw string!
            j += 1;
            while j < n {
                if bytes[j] == b'"' {
                    let mut k = j + 1;
                    let mut matched = 0usize;
                    while matched < hashes && k < n && bytes[k] == b'#' {
                        matched += 1;
                        k += 1;
                    }
                    if matched == hashes {
                        return Some((TokenKind::StringLit, k, true));
                    }
                }
                j += 1;
            }
            return Some((TokenKind::StringLit, n, false));
        }
        // Check raw identifier `r#ident` (plen == 1, hashes == 1, followed by ident start)
        if plen == 1 && hashes == 1 && j < n && is_ident_start(bytes[j], Language::Rust) {
            let mut k = j;
            while k < n && is_ident_continue(bytes[k], Language::Rust) {
                let Some(ch) = source[k..].chars().next() else {
                    break;
                };
                k += ch.len_utf8();
            }
            return Some((TokenKind::Ident, k, true));
        }
    }

    // Byte / C normal string `b"..."`, `c"..."`
    if (b == b'b' || b == b'c') && i + 1 < n && bytes[i + 1] == b'"' {
        let mut j = i + 2;
        while j < n {
            if bytes[j] == b'\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if bytes[j] == b'"' {
                return Some((TokenKind::StringLit, j + 1, true));
            }
            j += 1;
        }
        return Some((TokenKind::StringLit, n, false));
    }

    // Byte char literal `b'x'` or `b'\n'`
    if b == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
        let mut j = i + 2;
        while j < n {
            if bytes[j] == b'\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if bytes[j] == b'\'' {
                return Some((TokenKind::CharLit, j + 1, true));
            }
            if bytes[j] == b'\n' {
                return Some((TokenKind::CharLit, j, false));
            }
            j += 1;
        }
        return Some((TokenKind::CharLit, n, false));
    }

    None
}

fn lex_rust_apostrophe(source: &str, i: usize) -> Option<(TokenKind, usize, bool)> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    if i + 1 >= n {
        return Some((TokenKind::Punct('\''), i + 1, true));
    }
    // Escaped char literal `'\n'`, `'\''`, `'\u{...}'`
    if bytes[i + 1] == b'\\' {
        let mut j = i + 2;
        while j < n {
            if bytes[j] == b'\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if bytes[j] == b'\'' {
                return Some((TokenKind::CharLit, j + 1, true));
            }
            if bytes[j] == b'\n' {
                return Some((TokenKind::CharLit, j, false));
            }
            j += 1;
        }
        return Some((TokenKind::CharLit, n, false));
    }
    // Single-char literal `'a'`
    if let Some(ch) = source[i + 1..].chars().next() {
        let after = i + 1 + ch.len_utf8();
        if after < n && bytes[after] == b'\'' {
            return Some((TokenKind::CharLit, after + 1, true));
        }
    }
    // Rust lifetime `'a`, `'static`, `'_`
    if is_ident_start(bytes[i + 1], Language::Rust) {
        let mut j = i + 1;
        while j < n && is_ident_continue(bytes[j], Language::Rust) {
            let Some(ch) = source[j..].chars().next() else {
                break;
            };
            j += ch.len_utf8();
        }
        return Some((TokenKind::Lifetime, j, true));
    }
    Some((TokenKind::Punct('\''), i + 1, true))
}

fn try_lex_cpp_raw_string(bytes: &[u8], i: usize) -> Option<(usize, bool)> {
    let n = bytes.len();
    let mut j = i + 2; // after R"
    let delim_start = j;
    while j < n && bytes[j] != b'(' && bytes[j] != b'\n' && bytes[j] != b'\\' && bytes[j] != b'"' {
        j += 1;
    }
    if j >= n || bytes[j] != b'(' {
        return None;
    }
    let delim = &bytes[delim_start..j];
    j += 1; // past '('
    while j < n {
        if bytes[j] == b')' {
            let after_paren = j + 1;
            if after_paren + delim.len() < n
                && &bytes[after_paren..after_paren + delim.len()] == delim
                && bytes[after_paren + delim.len()] == b'"'
            {
                return Some((after_paren + delim.len() + 1, true));
            }
        }
        j += 1;
    }
    Some((n, false))
}

fn scan_js_template_chunk(bytes: &[u8], mut i: usize) -> (usize, bool, bool) {
    let n = bytes.len();
    while i < n {
        if bytes[i] == b'\\' && i + 1 < n {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            return (i + 1, false, true);
        }
        if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'{' {
            return (i + 2, true, false);
        }
        i += 1;
    }
    (n, false, false)
}

fn js_prev_allows_regex(source: &str, prev: Option<&Token>) -> bool {
    let Some(tok) = prev else {
        return true;
    };
    match tok.kind {
        TokenKind::Punct(c) => matches!(
            c,
            '(' | '['
                | '{'
                | ','
                | ';'
                | ':'
                | '='
                | '!'
                | '?'
                | '&'
                | '|'
                | '^'
                | '~'
                | '+'
                | '-'
                | '*'
                | '%'
        ),
        TokenKind::FatArrow => true,
        TokenKind::Ident => matches!(
            tok.text(source),
            "return"
                | "case"
                | "throw"
                | "typeof"
                | "void"
                | "delete"
                | "in"
                | "of"
                | "new"
                | "await"
                | "yield"
                | "else"
        ),
        _ => false,
    }
}

fn try_lex_js_regex(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    let mut i = start + 1;
    if i >= n || bytes[i] == b'\n' || bytes[i] == b'/' || bytes[i] == b'*' {
        return None;
    }
    let mut in_class = false;
    while i < n {
        match bytes[i] {
            b'\n' | b'\r' => return None,
            b'\\' => {
                if i + 1 >= n || bytes[i + 1] == b'\n' {
                    return None;
                }
                i += 2;
            }
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                i += 1;
                while i < n && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return Some(i);
            }
            _ => i += 1,
        }
    }
    None
}

fn lex_python_with_diags(
    source: &str,
    line_idx: &LineIndex,
    mut diags: Option<&mut Vec<SyntaxDiagnostic>>,
) -> Vec<Token> {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::with_capacity(n / 6 + 16);
    let mut grouping_depth: usize = 0;
    let mut at_line_start = true;

    while i < n {
        if at_line_start {
            // Measure indentation of this physical line
            let line_start = i;
            let mut indent = 0usize;
            let mut saw_space = false;
            let mut saw_tab = false;
            while i < n {
                match bytes[i] {
                    b' ' => {
                        indent += 1;
                        saw_space = true;
                        i += 1;
                    }
                    b'\t' => {
                        indent = (indent / 4 + 1) * 4;
                        saw_tab = true;
                        i += 1;
                    }
                    b'\r' => {
                        i += 1;
                    }
                    _ => break,
                }
            }
            if i >= n {
                break;
            }
            // Blank line or comment-only line: ignore completely for indentation
            if bytes[i] == b'\n' {
                i += 1;
                continue;
            }
            if bytes[i] == b'#' {
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
                continue;
            }
            if grouping_depth == 0 {
                if saw_space && saw_tab {
                    push_diag(
                        &mut diags,
                        source,
                        line_idx,
                        line_start,
                        "inconsistent use of tabs and spaces in indentation",
                    );
                }
                push_tok(
                    &mut tokens,
                    source,
                    line_idx,
                    TokenKind::PyNewline(indent),
                    line_start,
                    i,
                );
            }
            at_line_start = false;
        }

        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < n && (bytes[i + 1] == b'\n' || bytes[i + 1] == b'\r') {
            i += 1;
            if i < n && bytes[i] == b'\r' {
                i += 1;
            }
            if i < n && bytes[i] == b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\n' {
            i += 1;
            at_line_start = true;
            continue;
        }
        if b == b'#' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Python string with optional prefix (r, f, b, u, rb, rf, br, fr, case-insensitive)
        if let Some((end_pos, closed, triple)) = try_lex_python_string(bytes, i) {
            if !closed {
                push_diag(
                    &mut diags,
                    source,
                    line_idx,
                    i,
                    if triple {
                        "unclosed triple-quoted string literal"
                    } else {
                        "unclosed string literal"
                    },
                );
            }
            push_tok(
                &mut tokens,
                source,
                line_idx,
                TokenKind::StringLit,
                i,
                end_pos,
            );
            i = end_pos;
            continue;
        }

        // Identifiers
        if is_ident_start(b, Language::Python) {
            let start = i;
            let Some(ch) = source[i..].chars().next() else {
                break;
            };
            i += ch.len_utf8();
            while i < n && is_ident_continue(bytes[i], Language::Python) {
                let Some(ch) = source[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
            }
            push_tok(&mut tokens, source, line_idx, TokenKind::Ident, start, i);
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < n
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            push_tok(&mut tokens, source, line_idx, TokenKind::Number, start, i);
            continue;
        }

        if b == b'-' && i + 1 < n && bytes[i + 1] == b'>' {
            push_tok(&mut tokens, source, line_idx, TokenKind::Arrow, i, i + 2);
            i += 2;
            continue;
        }
        if b == b'.' && i + 2 < n && bytes[i + 1] == b'.' && bytes[i + 2] == b'.' {
            push_tok(&mut tokens, source, line_idx, TokenKind::Ellipsis, i, i + 3);
            i += 3;
            continue;
        }

        match b {
            b'(' | b'[' | b'{' => grouping_depth += 1,
            b')' | b']' | b'}' => grouping_depth = grouping_depth.saturating_sub(1),
            _ => {}
        }

        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        let next_i = i + ch.len_utf8();
        push_tok(
            &mut tokens,
            source,
            line_idx,
            TokenKind::Punct(ch),
            i,
            next_i,
        );
        i = next_i;
    }

    tokens
}

fn try_lex_python_string(bytes: &[u8], i: usize) -> Option<(usize, bool, bool)> {
    let n = bytes.len();
    let mut j = i;
    let mut prefix_len = 0usize;
    while j < n
        && prefix_len < 2
        && matches!(bytes[j].to_ascii_lowercase(), b'r' | b'f' | b'b' | b'u')
    {
        j += 1;
        prefix_len += 1;
    }
    if j >= n || (bytes[j] != b'"' && bytes[j] != b'\'') {
        return None;
    }
    let quote = bytes[j];
    // Triple-quoted string
    if j + 2 < n && bytes[j + 1] == quote && bytes[j + 2] == quote {
        j += 3;
        while j < n {
            if bytes[j] == b'\\' && j + 1 < n {
                j += 2;
                continue;
            }
            if bytes[j] == quote && j + 2 < n && bytes[j + 1] == quote && bytes[j + 2] == quote {
                return Some((j + 3, true, true));
            }
            j += 1;
        }
        return Some((n, false, true));
    }
    // Single-line string
    j += 1;
    while j < n {
        if bytes[j] == b'\\' && j + 1 < n {
            if bytes[j + 1] == b'\r' && j + 2 < n && bytes[j + 2] == b'\n' {
                j += 3;
            } else {
                j += 2;
            }
            continue;
        }
        if bytes[j] == quote {
            return Some((j + 1, true, false));
        }
        if bytes[j] == b'\n' {
            return Some((j, false, false));
        }
        j += 1;
    }
    Some((n, false, false))
}

// ── Reference & Call-Site Extraction ─────────────────────────────────────────

fn is_keyword(ident: &str, lang: Language) -> bool {
    match lang {
        Language::Rust => matches!(
            ident,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "Self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Language::TypeScript => matches!(
            ident,
            "abstract"
                | "as"
                | "async"
                | "await"
                | "boolean"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "debugger"
                | "declare"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "get"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "namespace"
                | "new"
                | "null"
                | "number"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "set"
                | "static"
                | "string"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "undefined"
                | "var"
                | "void"
                | "while"
                | "with"
                | "yield"
        ),
        Language::Python => matches!(
            ident,
            "False"
                | "None"
                | "True"
                | "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "self"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Language::Go => matches!(
            ident,
            "break"
                | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "fallthrough"
                | "false"
                | "for"
                | "func"
                | "go"
                | "goto"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "nil"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "true"
                | "type"
                | "var"
        ),
        Language::CLike(_) => matches!(
            ident,
            "abstract"
                | "as"
                | "async"
                | "auto"
                | "await"
                | "bool"
                | "boolean"
                | "break"
                | "byte"
                | "case"
                | "catch"
                | "char"
                | "class"
                | "const"
                | "constexpr"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "double"
                | "else"
                | "enum"
                | "explicit"
                | "extends"
                | "extension"
                | "extern"
                | "false"
                | "fileprivate"
                | "final"
                | "finally"
                | "float"
                | "for"
                | "foreach"
                | "fun"
                | "func"
                | "goto"
                | "guard"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "inline"
                | "int"
                | "interface"
                | "internal"
                | "is"
                | "let"
                | "long"
                | "namespace"
                | "new"
                | "nil"
                | "noexcept"
                | "null"
                | "nullptr"
                | "object"
                | "open"
                | "operator"
                | "override"
                | "package"
                | "private"
                | "protected"
                | "protocol"
                | "public"
                | "record"
                | "return"
                | "sealed"
                | "self"
                | "short"
                | "signed"
                | "sizeof"
                | "static"
                | "struct"
                | "super"
                | "suspend"
                | "switch"
                | "template"
                | "this"
                | "throw"
                | "throws"
                | "true"
                | "try"
                | "typedef"
                | "typename"
                | "union"
                | "unsigned"
                | "using"
                | "val"
                | "var"
                | "virtual"
                | "void"
                | "volatile"
                | "when"
                | "where"
                | "while"
        ),
    }
}

fn extract_references(source: &str, tokens: &[Token], lang: Language) -> Vec<IdentOccurrence> {
    let mut out = Vec::with_capacity(tokens.len() / 3);
    let len = tokens.len();
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != TokenKind::Ident {
            continue;
        }
        let name = tok.text(source);
        if is_keyword(name, lang) {
            continue;
        }
        let is_call = detect_call_after(tokens, idx, lang);
        out.push(IdentOccurrence {
            name: name.to_owned(),
            line: tok.line,
            col: tok.col,
            start_byte: tok.start,
            end_byte: tok.end,
            is_call,
        });
    }
    let _ = len;
    out
}

fn detect_call_after(tokens: &[Token], idx: usize, lang: Language) -> bool {
    let Some(next) = tokens.get(idx + 1) else {
        return false;
    };
    if next.is_punct('(') {
        return true;
    }
    // Rust macro invocation `foo!(...)` / `foo![...]` / `foo!{...}`
    if matches!(lang, Language::Rust) && next.is_punct('!') {
        if let Some(after_bang) = tokens.get(idx + 2) {
            if matches!(after_bang.kind, TokenKind::Punct('(' | '[' | '{')) {
                return true;
            }
        }
    }
    // Rust turbofish `foo::<T>(...)`
    if matches!(lang, Language::Rust) && next.kind == TokenKind::DoubleColon {
        if let Some(lt) = tokens.get(idx + 2) {
            if lt.is_punct('<') {
                if let Some(end_angle) = skip_balanced_angles(tokens, idx + 2) {
                    if tokens.get(end_angle).is_some_and(|t| t.is_punct('(')) {
                        return true;
                    }
                }
            }
        }
    }
    // Generic call `foo<T>(...)` in TS/Go/Java/C++/C#/Kotlin/Swift
    if !matches!(lang, Language::Rust | Language::Python) && next.is_punct('<') {
        if let Some(end_angle) = skip_balanced_angles(tokens, idx + 1) {
            if tokens.get(end_angle).is_some_and(|t| t.is_punct('(')) {
                return true;
            }
        }
    }
    false
}

// ── Shared Token Navigation & Signature Normalization Helpers ────────────────

fn skip_balanced(tokens: &[Token], start: usize, open: char, close: char) -> usize {
    if !tokens.get(start).is_some_and(|t| t.is_punct(open)) {
        return start;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        if tokens[i].is_punct(open) {
            depth += 1;
        } else if tokens[i].is_punct(close) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    tokens.len()
}

fn skip_balanced_angles(tokens: &[Token], start: usize) -> Option<usize> {
    if !tokens.get(start).is_some_and(|t| t.is_punct('<')) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Punct('<') => depth += 1,
            TokenKind::Punct('>') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            TokenKind::Punct(';' | '{' | '}') => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Normalize a multi-line declaration header slice into a clean single-line signature
/// (strips inline comments, collapses whitespace, zero arbitrary truncation).
fn normalize_signature(source: &str, start_byte: usize, end_byte: usize, lang: Language) -> String {
    let raw = source
        .get(start_byte..end_byte.min(source.len()))
        .unwrap_or("")
        .trim();
    let stripped = strip_comments_in_header(raw, lang);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() && !out.ends_with('(') {
                out.push(' ');
                prev_space = true;
            }
        } else {
            if matches!(ch, ')' | ',') {
                while out.ends_with(' ') {
                    out.pop();
                }
                if ch == ')' && out.ends_with(',') {
                    out.pop();
                }
            }
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_end().trim_end_matches('{').trim_end().to_owned()
}

fn strip_comments_in_header(raw: &str, lang: Language) -> String {
    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize;
    let mut in_str: Option<u8> = None;
    while let Some(ch) = raw[i..].chars().next() {
        let b = bytes[i];
        if let Some(q) = in_str {
            out.push(ch);
            if b == b'\\' {
                if let Some(next_ch) = raw[i + 1..].chars().next() {
                    out.push(next_ch);
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
            }
            if b == q {
                in_str = None;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || (matches!(lang, Language::Python | Language::TypeScript) && b == b'\'') {
            in_str = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if matches!(lang, Language::Python) && b == b'#' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if !matches!(lang, Language::Python) && b == b'/' && i + 1 < n {
            if bytes[i + 1] == b'/' {
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                let mut depth = 1usize;
                let nested = matches!(lang, Language::Rust);
                while i < n && depth > 0 {
                    if nested && bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push(' ');
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn skip_dotted_ident(tokens: &[Token], mut i: usize, end: usize) -> usize {
    if i < end && tokens[i].kind == TokenKind::Ident {
        i += 1;
        while i + 1 < end && tokens[i].is_punct('.') && tokens[i + 1].kind == TokenKind::Ident {
            i += 2;
        }
    }
    i
}

fn qualify(parent: Option<&str>, sep: &str, name: &str) -> String {
    match parent {
        Some(p) if !p.is_empty() => format!("{p}{sep}{name}"),
        _ => name.to_owned(),
    }
}

// ── 1. Rust Structural Parser ────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct RustScope {
    parent_display: String,
    qual_prefix: String,
    is_member_container: bool,
}

fn parse_rust(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
) -> (Vec<SymbolNode>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    parse_rust_block(
        source,
        tokens,
        line_idx,
        0,
        tokens.len(),
        None,
        &mut symbols,
        &mut imports,
    );
    (symbols, imports)
}

fn parse_rust_block(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    mut i: usize,
    end: usize,
    scope: Option<&RustScope>,
    symbols: &mut Vec<SymbolNode>,
    imports: &mut Vec<ImportEdge>,
) {
    while i < end {
        // Skip outer/inner attributes `#[...]` and `#![...]`
        if tokens[i].is_punct('#') {
            let mut j = i + 1;
            if j < end && tokens[j].is_punct('!') {
                j += 1;
            }
            if j < end && tokens[j].is_punct('[') {
                i = skip_balanced(tokens, j, '[', ']').min(end);
                continue;
            }
            i += 1;
            continue;
        }

        // Skip stray semicolons
        if tokens[i].is_punct(';') {
            i += 1;
            continue;
        }

        let item_start_idx = i;
        let item_start_byte = tokens[i].start;
        let item_start_line = tokens[i].line;

        // Parse visibility: `pub`, `pub(crate)`, `pub(super)`, `pub(in ...)`
        let mut visibility: Option<String> = None;
        if tokens[i].is_ident(source, "pub") {
            let vis_start = tokens[i].start;
            i += 1;
            if i < end && tokens[i].is_punct('(') {
                i = skip_balanced(tokens, i, '(', ')').min(end);
            }
            let vis_end = tokens[i - 1].end;
            visibility = Some(source[vis_start..vis_end].to_owned());
        }

        // Parse modifiers: `default`, `const`, `async`, `unsafe`, `extern ["ABI"]`
        let mut saw_const_modifier = false;
        let mut const_tok_idx = 0usize;
        while i < end {
            if tokens[i].is_ident(source, "default")
                || tokens[i].is_ident(source, "async")
                || tokens[i].is_ident(source, "unsafe")
            {
                i += 1;
            } else if tokens[i].is_ident(source, "const") {
                // Distinguish `const fn` / `const unsafe fn` from `const NAME: T = ...`
                let look = i + 1;
                if look < end
                    && (tokens[look].is_ident(source, "fn")
                        || tokens[look].is_ident(source, "unsafe")
                        || tokens[look].is_ident(source, "extern"))
                {
                    saw_const_modifier = true;
                    const_tok_idx = i;
                    i += 1;
                } else {
                    break;
                }
            } else if tokens[i].is_ident(source, "extern") {
                if i + 1 < end && tokens[i + 1].is_ident(source, "crate") {
                    break;
                }
                i += 1;
                if i < end && tokens[i].kind == TokenKind::StringLit {
                    i += 1;
                }
            } else {
                break;
            }
        }
        let _ = (saw_const_modifier, const_tok_idx);

        if i >= end {
            break;
        }

        let kw = if tokens[i].kind == TokenKind::Ident {
            tokens[i].text(source)
        } else {
            ""
        };

        match kw {
            "use" => {
                let use_line = tokens[i].line;
                i += 1;
                let tree_start = i;
                while i < end && !tokens[i].is_punct(';') {
                    if tokens[i].is_punct('{') {
                        i = skip_balanced(tokens, i, '{', '}').min(end);
                    } else {
                        i += 1;
                    }
                }
                let tree_end = i;
                if i < end && tokens[i].is_punct(';') {
                    i += 1;
                }
                collect_rust_use_edges(
                    source,
                    &tokens[tree_start..tree_end],
                    use_line,
                    "",
                    imports,
                );
            }
            "extern" if i + 1 < end && tokens[i + 1].is_ident(source, "crate") => {
                let line = tokens[i].line;
                if let Some(crate_tok) = tokens.get(i + 2).filter(|t| t.kind == TokenKind::Ident) {
                    let cname = crate_tok.text(source).to_owned();
                    imports.push(ImportEdge {
                        raw_path: cname.clone(),
                        imported_names: vec![cname],
                        line,
                    });
                }
                i = advance_past_rust_item(tokens, i, end);
            }
            "fn" => {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let name_line = name_tok.line;
                    let name_col = name_tok.col;
                    let (header_end_byte, body_end_idx, item_end_byte) =
                        scan_rust_decl_end(tokens, i + 2, end);
                    let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end_byte,
                        Language::Rust,
                    );
                    let kind = if scope.is_some_and(|s| s.is_member_container) {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    let parent = scope.map(|s| s.parent_display.clone());
                    let qualified_name =
                        qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name,
                        kind,
                        visibility,
                        parent,
                        start_line: item_start_line,
                        end_line,
                        start_byte: item_start_byte,
                        end_byte: item_end_byte,
                        name_line,
                        name_col,
                        signature: sig,
                    });
                    i = body_end_idx;
                } else {
                    i = advance_past_rust_item(tokens, i + 1, end);
                }
            }
            "struct" | "enum" | "trait" => {
                let kind = match kw {
                    "struct" => SymbolKind::Struct,
                    "enum" => SymbolKind::Enum,
                    _ => SymbolKind::Trait,
                };
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let name_line = name_tok.line;
                    let name_col = name_tok.col;
                    let (header_end_byte, brace_open_idx, body_end_idx, item_end_byte) =
                        scan_rust_item_with_body(tokens, i + 2, end);
                    let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end_byte,
                        Language::Rust,
                    );
                    let parent = scope.map(|s| s.parent_display.clone());
                    let qualified_name =
                        qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &name);
                    symbols.push(SymbolNode {
                        name: name.clone(),
                        qualified_name: qualified_name.clone(),
                        kind,
                        visibility,
                        parent,
                        start_line: item_start_line,
                        end_line,
                        start_byte: item_start_byte,
                        end_byte: item_end_byte,
                        name_line,
                        name_col,
                        signature: sig,
                    });
                    if kind == SymbolKind::Trait {
                        if let Some(open_idx) = brace_open_idx {
                            let inner_scope = RustScope {
                                parent_display: qualified_name.clone(),
                                qual_prefix: qualified_name,
                                is_member_container: true,
                            };
                            parse_rust_block(
                                source,
                                tokens,
                                line_idx,
                                open_idx + 1,
                                body_end_idx.saturating_sub(1),
                                Some(&inner_scope),
                                symbols,
                                imports,
                            );
                        }
                    }
                    i = body_end_idx;
                } else {
                    i = advance_past_rust_item(tokens, i + 1, end);
                }
            }
            "impl" => {
                let impl_kw_idx = i;
                let (header_end_byte, brace_open_idx, body_end_idx, item_end_byte) =
                    scan_rust_item_with_body(tokens, i + 1, end);
                let header_end_tok = brace_open_idx.unwrap_or(body_end_idx);
                let (target_name, trait_name, name_tok_opt) =
                    parse_rust_impl_header(source, tokens, impl_kw_idx + 1, header_end_tok);
                let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                let sig =
                    normalize_signature(source, item_start_byte, header_end_byte, Language::Rust);
                let display_qname = match &trait_name {
                    Some(tr) => format!("impl {tr} for {target_name}"),
                    None => format!("impl {target_name}"),
                };
                let (name_line, name_col) = name_tok_opt
                    .map(|t| (t.line, t.col))
                    .unwrap_or((tokens[impl_kw_idx].line, tokens[impl_kw_idx].col));
                let qual_prefix = match &trait_name {
                    Some(tr) => format!("<{target_name} as {tr}>"),
                    None => qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &target_name),
                };
                let parent = scope.map(|s| s.parent_display.clone());
                symbols.push(SymbolNode {
                    name: target_name,
                    qualified_name: display_qname.clone(),
                    kind: SymbolKind::Impl,
                    visibility,
                    parent,
                    start_line: item_start_line,
                    end_line,
                    start_byte: item_start_byte,
                    end_byte: item_end_byte,
                    name_line,
                    name_col,
                    signature: sig,
                });
                if let Some(open_idx) = brace_open_idx {
                    let inner_scope = RustScope {
                        parent_display: display_qname,
                        qual_prefix,
                        is_member_container: true,
                    };
                    parse_rust_block(
                        source,
                        tokens,
                        line_idx,
                        open_idx + 1,
                        body_end_idx.saturating_sub(1),
                        Some(&inner_scope),
                        symbols,
                        imports,
                    );
                }
                i = body_end_idx;
            }
            "mod" => {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let name_line = name_tok.line;
                    let name_col = name_tok.col;
                    let (header_end_byte, brace_open_idx, body_end_idx, item_end_byte) =
                        scan_rust_item_with_body(tokens, i + 2, end);
                    let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end_byte,
                        Language::Rust,
                    );
                    let parent = scope.map(|s| s.parent_display.clone());
                    let qualified_name =
                        qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &name);
                    if brace_open_idx.is_none() {
                        // External `mod foo;` acts as a module import edge!
                        imports.push(ImportEdge {
                            raw_path: name.clone(),
                            imported_names: vec![name.clone()],
                            line: name_line,
                        });
                    }
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qualified_name.clone(),
                        kind: SymbolKind::Module,
                        visibility,
                        parent,
                        start_line: item_start_line,
                        end_line,
                        start_byte: item_start_byte,
                        end_byte: item_end_byte,
                        name_line,
                        name_col,
                        signature: sig,
                    });
                    if let Some(open_idx) = brace_open_idx {
                        let inner_scope = RustScope {
                            parent_display: qualified_name.clone(),
                            qual_prefix: qualified_name,
                            is_member_container: false,
                        };
                        parse_rust_block(
                            source,
                            tokens,
                            line_idx,
                            open_idx + 1,
                            body_end_idx.saturating_sub(1),
                            Some(&inner_scope),
                            symbols,
                            imports,
                        );
                    }
                    i = body_end_idx;
                } else {
                    i = advance_past_rust_item(tokens, i + 1, end);
                }
            }
            "type" | "const" | "static" => {
                let kind = match kw {
                    "type" => SymbolKind::TypeAlias,
                    "const" => SymbolKind::Const,
                    _ => SymbolKind::Static,
                };
                let mut name_idx = i + 1;
                if kw == "static"
                    && tokens
                        .get(name_idx)
                        .is_some_and(|t| t.is_ident(source, "mut"))
                {
                    name_idx += 1;
                }
                if let Some(name_tok) = tokens.get(name_idx).filter(|t| t.kind == TokenKind::Ident)
                {
                    let name = name_tok.text(source).to_owned();
                    let name_line = name_tok.line;
                    let name_col = name_tok.col;
                    let mut j = name_idx + 1;
                    let mut header_end_byte = name_tok.end;
                    let mut found_eq = false;
                    while j < end && !tokens[j].is_punct(';') {
                        if !found_eq && tokens[j].is_punct('=') {
                            header_end_byte = tokens[j - 1].end;
                            found_eq = true;
                        }
                        if tokens[j].is_punct('{') {
                            j = skip_balanced(tokens, j, '{', '}').min(end);
                        } else if tokens[j].is_punct('(') {
                            j = skip_balanced(tokens, j, '(', ')').min(end);
                        } else if tokens[j].is_punct('[') {
                            j = skip_balanced(tokens, j, '[', ']').min(end);
                        } else {
                            j += 1;
                        }
                    }
                    let item_end_byte = if j < end {
                        tokens[j].end
                    } else {
                        tokens[j.saturating_sub(1)].end
                    };
                    if !found_eq {
                        header_end_byte = if j > item_start_idx {
                            tokens[j - 1].end
                        } else {
                            item_end_byte
                        };
                    }
                    let next_i = if j < end && tokens[j].is_punct(';') {
                        j + 1
                    } else {
                        j
                    };
                    let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end_byte,
                        Language::Rust,
                    );
                    let parent = scope.map(|s| s.parent_display.clone());
                    let qualified_name =
                        qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name,
                        kind,
                        visibility,
                        parent,
                        start_line: item_start_line,
                        end_line,
                        start_byte: item_start_byte,
                        end_byte: item_end_byte,
                        name_line,
                        name_col,
                        signature: sig,
                    });
                    i = next_i;
                } else {
                    i = advance_past_rust_item(tokens, i + 1, end);
                }
            }
            "macro_rules" if i + 1 < end && tokens[i + 1].is_punct('!') => {
                if let Some(name_tok) = tokens.get(i + 2).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let name_line = name_tok.line;
                    let name_col = name_tok.col;
                    let header_end_byte = name_tok.end;
                    let mut j = i + 3;
                    if j < end {
                        j = match tokens[j].kind {
                            TokenKind::Punct('{') => skip_balanced(tokens, j, '{', '}').min(end),
                            TokenKind::Punct('(') => skip_balanced(tokens, j, '(', ')').min(end),
                            TokenKind::Punct('[') => skip_balanced(tokens, j, '[', ']').min(end),
                            _ => j,
                        };
                    }
                    if j < end && tokens[j].is_punct(';') {
                        j += 1;
                    }
                    let item_end_byte = tokens[j.saturating_sub(1)].end;
                    let end_line = line_idx.line_of(item_end_byte.saturating_sub(1));
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end_byte,
                        Language::Rust,
                    );
                    let parent = scope.map(|s| s.parent_display.clone());
                    let qualified_name =
                        qualify(scope.map(|s| s.qual_prefix.as_str()), "::", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name,
                        kind: SymbolKind::Macro,
                        visibility,
                        parent,
                        start_line: item_start_line,
                        end_line,
                        start_byte: item_start_byte,
                        end_byte: item_end_byte,
                        name_line,
                        name_col,
                        signature: sig,
                    });
                    i = j;
                } else {
                    i = advance_past_rust_item(tokens, i + 1, end);
                }
            }
            _ => {
                // Skip unknown top-level token / macro invocation (`foo! { ... }` or `extern "C" { ... }`)
                if tokens[i].is_punct('{') {
                    // e.g. `extern "C" { fn ...; }` block: recurse inside!
                    let close_after = skip_balanced(tokens, i, '{', '}').min(end);
                    parse_rust_block(
                        source,
                        tokens,
                        line_idx,
                        i + 1,
                        close_after.saturating_sub(1),
                        scope,
                        symbols,
                        imports,
                    );
                    i = close_after;
                } else {
                    i = advance_past_rust_item(tokens, i, end);
                    if i == item_start_idx {
                        i += 1;
                    }
                }
            }
        }
    }
}

fn scan_rust_decl_end(tokens: &[Token], mut i: usize, end: usize) -> (usize, usize, usize) {
    while i < end {
        match tokens[i].kind {
            TokenKind::Punct('(') => i = skip_balanced(tokens, i, '(', ')').min(end),
            TokenKind::Punct('[') => i = skip_balanced(tokens, i, '[', ']').min(end),
            TokenKind::Punct('{') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                let after = skip_balanced(tokens, i, '{', '}').min(end);
                let end_byte = tokens[after.saturating_sub(1)].end;
                return (header_end, after, end_byte);
            }
            TokenKind::Punct(';') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                return (header_end, i + 1, tokens[i].end);
            }
            _ => i += 1,
        }
    }
    let end_byte = tokens[end.saturating_sub(1)].end;
    (end_byte, end, end_byte)
}

fn scan_rust_item_with_body(
    tokens: &[Token],
    mut i: usize,
    end: usize,
) -> (usize, Option<usize>, usize, usize) {
    while i < end {
        match tokens[i].kind {
            TokenKind::Punct('(') => i = skip_balanced(tokens, i, '(', ')').min(end),
            TokenKind::Punct('[') => i = skip_balanced(tokens, i, '[', ']').min(end),
            TokenKind::Punct('{') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                let after = skip_balanced(tokens, i, '{', '}').min(end);
                let end_byte = tokens[after.saturating_sub(1)].end;
                return (header_end, Some(i), after, end_byte);
            }
            TokenKind::Punct(';') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                return (header_end, None, i + 1, tokens[i].end);
            }
            _ => i += 1,
        }
    }
    let end_byte = tokens[end.saturating_sub(1)].end;
    (end_byte, None, end, end_byte)
}

fn advance_past_rust_item(tokens: &[Token], mut i: usize, end: usize) -> usize {
    if i >= end {
        return end;
    }
    while i < end {
        match tokens[i].kind {
            TokenKind::Punct(';') => return i + 1,
            TokenKind::Punct('{') => return skip_balanced(tokens, i, '{', '}').min(end),
            TokenKind::Punct('(') => i = skip_balanced(tokens, i, '(', ')').min(end),
            TokenKind::Punct('[') => i = skip_balanced(tokens, i, '[', ']').min(end),
            _ => i += 1,
        }
    }
    end
}

fn parse_rust_impl_header(
    source: &str,
    tokens: &[Token],
    mut i: usize,
    end: usize,
) -> (String, Option<String>, Option<Token>) {
    // Skip `impl<...>` generic params
    if i < end && tokens[i].is_punct('<') {
        if let Some(after) = skip_balanced_angles(tokens, i) {
            i = after.min(end);
        }
    }
    // Find top-level `for` and `where`
    let mut for_idx: Option<usize> = None;
    let mut where_idx = end;
    let mut j = i;
    while j < end {
        match tokens[j].kind {
            TokenKind::Punct('<') => {
                j = skip_balanced_angles(tokens, j).unwrap_or(j + 1).min(end);
            }
            TokenKind::Punct('(') => j = skip_balanced(tokens, j, '(', ')').min(end),
            TokenKind::Punct('[') => j = skip_balanced(tokens, j, '[', ']').min(end),
            TokenKind::Ident if tokens[j].text(source) == "for" && for_idx.is_none() => {
                for_idx = Some(j);
                j += 1;
            }
            TokenKind::Ident if tokens[j].text(source) == "where" => {
                where_idx = j;
                break;
            }
            _ => j += 1,
        }
    }

    let extract_type_name = |from: usize, to: usize| -> (String, Option<Token>) {
        // Walk path segments skipping generic args `<...>` to find the primary type identifier
        let mut last_ident: Option<Token> = None;
        let mut k = from;
        while k < to {
            match tokens[k].kind {
                TokenKind::Punct('<') => {
                    k = skip_balanced_angles(tokens, k).unwrap_or(k + 1).min(to);
                }
                TokenKind::Ident => {
                    let txt = tokens[k].text(source);
                    if !matches!(txt, "mut" | "const" | "dyn" | "ref") {
                        last_ident = Some(tokens[k]);
                    }
                    k += 1;
                }
                _ => k += 1,
            }
        }
        match last_ident {
            Some(tok) => (tok.text(source).to_owned(), Some(tok)),
            None => {
                if from < to {
                    let s = normalize_signature(
                        source,
                        tokens[from].start,
                        tokens[to - 1].end,
                        Language::Rust,
                    );
                    (s, Some(tokens[from]))
                } else {
                    ("_".to_owned(), None)
                }
            }
        }
    };

    if let Some(fidx) = for_idx {
        let (tr_name, _) = extract_type_name(i, fidx);
        let (ty_name, ty_tok) = extract_type_name(fidx + 1, where_idx);
        (ty_name, Some(tr_name), ty_tok)
    } else {
        let (ty_name, ty_tok) = extract_type_name(i, where_idx);
        (ty_name, None, ty_tok)
    }
}

fn collect_rust_use_edges(
    source: &str,
    tokens: &[Token],
    line: usize,
    prefix: &str,
    imports: &mut Vec<ImportEdge>,
) {
    let mut i = 0usize;
    let n = tokens.len();
    let mut segs: Vec<&str> = Vec::new();
    while i < n {
        if tokens[i].is_punct('{') {
            let after = skip_balanced(tokens, i, '{', '}');
            let base = join_rust_path(prefix, &segs);
            let inner = &tokens[i + 1..after.saturating_sub(1)];
            // Split top-level comma items inside `{ ... }`
            let mut item_start = 0usize;
            let mut depth = 0usize;
            for (k, tok) in inner.iter().enumerate() {
                if tok.is_punct('{') {
                    depth += 1;
                } else if tok.is_punct('}') {
                    depth = depth.saturating_sub(1);
                } else if tok.is_punct(',') && depth == 0 {
                    collect_rust_use_edges(source, &inner[item_start..k], line, &base, imports);
                    item_start = k + 1;
                }
            }
            if item_start < inner.len() {
                collect_rust_use_edges(source, &inner[item_start..], line, &base, imports);
            }
            return;
        }
        if tokens[i].kind == TokenKind::Ident {
            let txt = tokens[i].text(source);
            if txt == "as" {
                break;
            }
            segs.push(txt);
        } else if tokens[i].is_punct('*') {
            segs.push("*");
        }
        i += 1;
    }
    if segs.is_empty() && prefix.is_empty() {
        return;
    }
    let full = join_rust_path(prefix, &segs);
    let (raw_path, imported_names) = if segs.last() == Some(&"self") {
        let p = full.strip_suffix("::self").unwrap_or(&full).to_owned();
        let leaf = p.rsplit("::").next().unwrap_or(&p).to_owned();
        (p, vec![leaf])
    } else if segs.last() == Some(&"*") {
        let p = full.strip_suffix("::*").unwrap_or(&full).to_owned();
        (p, Vec::new())
    } else {
        let leaf = full.rsplit("::").next().unwrap_or(&full).to_owned();
        let mod_path = full
            .rsplit_once("::")
            .map(|(m, _)| m.to_owned())
            .unwrap_or_else(|| full.clone());
        (mod_path, vec![leaf])
    };
    if !raw_path.is_empty() {
        if let Some(last) = imports
            .last_mut()
            .filter(|e| e.line == line && e.raw_path == raw_path)
        {
            for name in imported_names {
                if !last.imported_names.contains(&name) {
                    last.imported_names.push(name);
                }
            }
        } else {
            imports.push(ImportEdge {
                raw_path,
                imported_names,
                line,
            });
        }
    }
}

fn join_rust_path(prefix: &str, segs: &[&str]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !prefix.is_empty() {
        parts.push(prefix);
    }
    parts.extend(segs.iter().copied());
    parts.join("::")
}

// ── 2. TypeScript / JavaScript / TSX / JSX Structural Parser ─────────────────

fn parse_typescript(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
) -> (Vec<SymbolNode>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    parse_ts_block(
        source,
        tokens,
        line_idx,
        0,
        tokens.len(),
        None,
        &mut symbols,
        &mut imports,
    );
    (symbols, imports)
}

fn parse_ts_block(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    mut i: usize,
    end: usize,
    parent: Option<&str>,
    symbols: &mut Vec<SymbolNode>,
    imports: &mut Vec<ImportEdge>,
) {
    while i < end {
        if tokens[i].is_punct(';') {
            i += 1;
            continue;
        }
        // Skip TS decorators `@decorator(...)`
        if tokens[i].is_punct('@') {
            i = skip_dotted_ident(tokens, i + 1, end);
            if i < end && tokens[i].is_punct('(') {
                i = skip_balanced(tokens, i, '(', ')').min(end);
            }
            continue;
        }

        // `import ... from "..."` or `import "..."`
        if tokens[i].is_ident(source, "import") {
            let line = tokens[i].line;
            let (edge_opt, next_i) = parse_ts_import_or_reexport(source, tokens, i, end, line);
            if let Some(edge) = edge_opt {
                imports.push(edge);
            }
            i = next_i;
            continue;
        }

        let item_start_idx = i;
        let item_start_byte = tokens[i].start;
        let item_start_line = tokens[i].line;
        let mut visibility: Option<String> = None;

        // Parse export / declare / abstract / async / default modifiers
        let mut is_export = false;
        while i < end {
            if tokens[i].is_ident(source, "export") {
                is_export = true;
                visibility = Some("export".to_owned());
                i += 1;
                // Check `export { ... } from "..."` or `export * from "..."`
                if i < end && (tokens[i].is_punct('{') || tokens[i].is_punct('*')) {
                    let (edge_opt, next_i) = parse_ts_import_or_reexport(
                        source,
                        tokens,
                        item_start_idx,
                        end,
                        item_start_line,
                    );
                    if let Some(edge) = edge_opt {
                        imports.push(edge);
                    }
                    i = next_i;
                    is_export = false;
                    break;
                }
            } else if tokens[i].is_ident(source, "default") {
                if is_export {
                    visibility = Some("export default".to_owned());
                }
                i += 1;
            } else if tokens[i].is_ident(source, "declare")
                || tokens[i].is_ident(source, "abstract")
                || tokens[i].is_ident(source, "async")
            {
                i += 1;
            } else {
                break;
            }
        }
        if i >= end
            || (item_start_idx < i
                && !is_export
                && tokens[item_start_idx].is_ident(source, "export"))
        {
            continue;
        }

        let kw = if tokens[i].kind == TokenKind::Ident {
            tokens[i].text(source)
        } else {
            ""
        };

        match kw {
            "function" => {
                let mut name_idx = i + 1;
                if name_idx < end && tokens[name_idx].is_punct('*') {
                    name_idx += 1;
                }
                if let Some(name_tok) = tokens.get(name_idx).filter(|t| t.kind == TokenKind::Ident)
                {
                    let name = name_tok.text(source).to_owned();
                    let (header_end, body_end, end_byte) =
                        scan_ts_decl_end(tokens, name_idx + 1, end);
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end,
                        Language::TypeScript,
                    );
                    let qname = qualify(parent, ".", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname,
                        kind: SymbolKind::Function,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    i = body_end;
                } else {
                    i = advance_ts_statement(tokens, i, end);
                }
            }
            "class" => {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let (header_end, brace_open, body_end, end_byte) =
                        scan_ts_braced_item(tokens, i + 2, end);
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end,
                        Language::TypeScript,
                    );
                    let qname = qualify(parent, ".", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Class,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    if let Some(open_idx) = brace_open {
                        parse_ts_class_body(
                            source,
                            tokens,
                            line_idx,
                            open_idx + 1,
                            body_end.saturating_sub(1),
                            &qname,
                            symbols,
                        );
                    }
                    i = body_end;
                } else {
                    i = advance_ts_statement(tokens, i, end);
                }
            }
            "interface" | "enum" => {
                let kind = if kw == "interface" {
                    SymbolKind::Interface
                } else {
                    SymbolKind::Enum
                };
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let (header_end, _, body_end, end_byte) =
                        scan_ts_braced_item(tokens, i + 2, end);
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end,
                        Language::TypeScript,
                    );
                    let qname = qualify(parent, ".", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname,
                        kind,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    i = body_end;
                } else {
                    i = advance_ts_statement(tokens, i, end);
                }
            }
            "namespace" | "module" => {
                if let Some(name_tok) = tokens
                    .get(i + 1)
                    .filter(|t| t.kind == TokenKind::Ident || t.kind == TokenKind::StringLit)
                {
                    let name = name_tok.text(source).trim_matches(['"', '\'']).to_owned();
                    let (header_end, brace_open, body_end, end_byte) =
                        scan_ts_braced_item(tokens, i + 2, end);
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end,
                        Language::TypeScript,
                    );
                    let qname = qualify(parent, ".", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Namespace,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    if let Some(open_idx) = brace_open {
                        parse_ts_block(
                            source,
                            tokens,
                            line_idx,
                            open_idx + 1,
                            body_end.saturating_sub(1),
                            Some(&qname),
                            symbols,
                            imports,
                        );
                    }
                    i = body_end;
                } else {
                    i = advance_ts_statement(tokens, i, end);
                }
            }
            "type" => {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    // Confirm `=` appears (so `type` isn't a variable name in JS)
                    let mut j = i + 2;
                    if j < end && tokens[j].is_punct('<') {
                        j = skip_balanced_angles(tokens, j).unwrap_or(j + 1).min(end);
                    }
                    if j < end && tokens[j].is_punct('=') {
                        let name = name_tok.text(source).to_owned();
                        let stmt_end = advance_ts_statement(tokens, j + 1, end);
                        let end_byte = tokens[stmt_end.saturating_sub(1)].end;
                        let sig = normalize_signature(
                            source,
                            item_start_byte,
                            tokens[j].end,
                            Language::TypeScript,
                        );
                        let qname = qualify(parent, ".", &name);
                        symbols.push(SymbolNode {
                            name,
                            qualified_name: qname,
                            kind: SymbolKind::TypeAlias,
                            visibility,
                            parent: parent.map(str::to_owned),
                            start_line: item_start_line,
                            end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                            start_byte: item_start_byte,
                            end_byte,
                            name_line: name_tok.line,
                            name_col: name_tok.col,
                            signature: sig,
                        });
                        i = stmt_end;
                        continue;
                    }
                }
                i = advance_ts_statement(tokens, i, end);
            }
            "const" if i + 1 < end && tokens[i + 1].is_ident(source, "enum") => {
                // `const enum Foo { ... }`
                if let Some(name_tok) = tokens.get(i + 2).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    let (header_end, _, body_end, end_byte) =
                        scan_ts_braced_item(tokens, i + 3, end);
                    let sig = normalize_signature(
                        source,
                        item_start_byte,
                        header_end,
                        Language::TypeScript,
                    );
                    let qname = qualify(parent, ".", &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname,
                        kind: SymbolKind::Enum,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    i = body_end;
                } else {
                    i = advance_ts_statement(tokens, i, end);
                }
            }
            "const" | "let" | "var" => {
                if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident) {
                    let name = name_tok.text(source).to_owned();
                    // Check for `require("...")` or arrow/function initializer
                    let mut j = i + 2;
                    // Optional TS type annotation `: ...`
                    if j < end && tokens[j].is_punct(':') {
                        j += 1;
                        while j < end && !tokens[j].is_punct('=') && !tokens[j].is_punct(';') {
                            j = skip_ts_group_or_one(tokens, j, end);
                        }
                    }
                    if j < end && tokens[j].is_punct('=') {
                        let rhs_start = j + 1;
                        // Check `const x = require("mod")`
                        if rhs_start + 2 < end
                            && tokens[rhs_start].is_ident(source, "require")
                            && tokens[rhs_start + 1].is_punct('(')
                            && tokens[rhs_start + 2].kind == TokenKind::StringLit
                        {
                            let raw = unquote_js_string(tokens[rhs_start + 2].text(source));
                            if !raw.is_empty() {
                                imports.push(ImportEdge {
                                    raw_path: raw,
                                    imported_names: vec![name.clone()],
                                    line: name_tok.line,
                                });
                            }
                        }
                        let (is_fn_val, sig_end_byte, stmt_end) =
                            analyze_ts_var_initializer(source, tokens, rhs_start, end);
                        let end_byte = tokens[stmt_end.saturating_sub(1)].end;
                        if is_fn_val || is_export {
                            let kind = if is_fn_val {
                                SymbolKind::Function
                            } else {
                                SymbolKind::Const
                            };
                            let header_end = if is_fn_val {
                                sig_end_byte
                            } else {
                                tokens[j.saturating_sub(1)].end
                            };
                            let sig = normalize_signature(
                                source,
                                item_start_byte,
                                header_end,
                                Language::TypeScript,
                            );
                            let qname = qualify(parent, ".", &name);
                            symbols.push(SymbolNode {
                                name,
                                qualified_name: qname,
                                kind,
                                visibility,
                                parent: parent.map(str::to_owned),
                                start_line: item_start_line,
                                end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                                start_byte: item_start_byte,
                                end_byte,
                                name_line: name_tok.line,
                                name_col: name_tok.col,
                                signature: sig,
                            });
                        }
                        i = stmt_end;
                        continue;
                    }
                }
                i = advance_ts_statement(tokens, i, end);
            }
            _ => {
                i = advance_ts_statement(tokens, i, end);
                if i == item_start_idx {
                    i += 1;
                }
            }
        }
    }
}

fn parse_ts_class_body(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    mut i: usize,
    end: usize,
    class_qname: &str,
    symbols: &mut Vec<SymbolNode>,
) {
    while i < end {
        if tokens[i].is_punct(';') {
            i += 1;
            continue;
        }
        // Skip decorators
        if tokens[i].is_punct('@') {
            i = skip_dotted_ident(tokens, i + 1, end);
            if i < end && tokens[i].is_punct('(') {
                i = skip_balanced(tokens, i, '(', ')').min(end);
            }
            continue;
        }
        let member_start = i;
        let start_byte = tokens[i].start;
        let start_line = tokens[i].line;
        let mut visibility: Option<String> = None;

        while i < end && tokens[i].kind == TokenKind::Ident {
            let t = tokens[i].text(source);
            if matches!(t, "public" | "private" | "protected") {
                visibility = Some(t.to_owned());
                i += 1;
            } else if matches!(
                t,
                "static" | "readonly" | "abstract" | "async" | "override" | "declare"
            ) || (matches!(t, "get" | "set")
                && tokens
                    .get(i + 1)
                    .is_some_and(|n| n.kind == TokenKind::Ident))
            {
                i += 1;
            } else {
                break;
            }
        }
        if i >= end {
            break;
        }
        // Static initializer block `static { ... }`
        if tokens[i].is_punct('{') {
            i = skip_balanced(tokens, i, '{', '}').min(end);
            continue;
        }
        // Optional JS private `#name` or generator `*name`
        if tokens[i].is_punct('#') || tokens[i].is_punct('*') {
            i += 1;
        }
        if i >= end || tokens[i].kind != TokenKind::Ident {
            i = advance_ts_statement(tokens, i, end);
            if i == member_start {
                i += 1;
            }
            continue;
        }
        let name_tok = tokens[i];
        let name = name_tok.text(source).to_owned();
        let mut j = i + 1;
        if j < end && tokens[j].is_punct('?') {
            j += 1;
        }
        if j < end && tokens[j].is_punct('<') {
            j = skip_balanced_angles(tokens, j).unwrap_or(j + 1).min(end);
        }
        // Method: `name(...) [: Ret] { ... }` or abstract `name(...): Ret;`
        if j < end && tokens[j].is_punct('(') {
            let (header_end, body_end, end_byte) = scan_ts_decl_end(tokens, j, end);
            let sig = normalize_signature(source, start_byte, header_end, Language::TypeScript);
            symbols.push(SymbolNode {
                name: name.clone(),
                qualified_name: format!("{class_qname}.{name}"),
                kind: SymbolKind::Method,
                visibility,
                parent: Some(class_qname.to_owned()),
                start_line,
                end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                start_byte,
                end_byte,
                name_line: name_tok.line,
                name_col: name_tok.col,
                signature: sig,
            });
            i = body_end;
            continue;
        }
        // Arrow-function class field: `handler = (...) => { ... }`
        if j < end && tokens[j].is_punct(':') {
            j += 1;
            while j < end && !tokens[j].is_punct('=') && !tokens[j].is_punct(';') {
                if tokens[j].line > start_line && tokens[j].is_punct('{') {
                    break;
                }
                j = skip_ts_group_or_one(tokens, j, end);
            }
        }
        if j < end && tokens[j].is_punct('=') {
            let (is_fn_val, sig_end, stmt_end) =
                analyze_ts_var_initializer(source, tokens, j + 1, end);
            if is_fn_val {
                let end_byte = tokens[stmt_end.saturating_sub(1)].end;
                let sig = normalize_signature(source, start_byte, sig_end, Language::TypeScript);
                symbols.push(SymbolNode {
                    name: name.clone(),
                    qualified_name: format!("{class_qname}.{name}"),
                    kind: SymbolKind::Method,
                    visibility,
                    parent: Some(class_qname.to_owned()),
                    start_line,
                    end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                    start_byte,
                    end_byte,
                    name_line: name_tok.line,
                    name_col: name_tok.col,
                    signature: sig,
                });
            }
            i = stmt_end;
            continue;
        }

        i = advance_ts_statement(tokens, i, end);
        if i == member_start {
            i += 1;
        }
    }
}

fn analyze_ts_var_initializer(
    source: &str,
    tokens: &[Token],
    rhs_start: usize,
    end: usize,
) -> (bool, usize, usize) {
    let mut j = rhs_start;
    if j >= end {
        return (false, tokens[end.saturating_sub(1)].end, end);
    }
    if tokens[j].is_ident(source, "async") {
        j += 1;
    }
    // `const f = function(...) { ... }`
    if j < end && tokens[j].is_ident(source, "function") {
        let (header_end, body_end, _) = scan_ts_decl_end(tokens, j + 1, end);
        let stmt_end = if body_end < end && tokens[body_end].is_punct(';') {
            body_end + 1
        } else {
            body_end
        };
        return (true, header_end, stmt_end);
    }
    // Arrow function: `[<T>] (...) [: Ret] => ...` OR `ident => ...`
    let mut probe = j;
    if probe < end && tokens[probe].is_punct('<') {
        if let Some(after) = skip_balanced_angles(tokens, probe) {
            probe = after;
        }
    }
    let mut is_arrow = false;
    let mut arrow_idx = 0usize;
    if probe < end && tokens[probe].is_punct('(') {
        let after_params = skip_balanced(tokens, probe, '(', ')').min(end);
        let mut k = after_params;
        // Optional return type `: Ret` before `=>`
        if k < end && tokens[k].is_punct(':') {
            k += 1;
            while k < end && tokens[k].kind != TokenKind::FatArrow && !tokens[k].is_punct(';') {
                k = skip_ts_group_or_one(tokens, k, end);
            }
        }
        if k < end && tokens[k].kind == TokenKind::FatArrow {
            is_arrow = true;
            arrow_idx = k;
        }
    } else if probe + 1 < end
        && tokens[probe].kind == TokenKind::Ident
        && tokens[probe + 1].kind == TokenKind::FatArrow
    {
        is_arrow = true;
        arrow_idx = probe + 1;
    }

    if is_arrow {
        let sig_end = tokens[arrow_idx].end;
        let body_start = arrow_idx + 1;
        let stmt_end = if body_start < end && tokens[body_start].is_punct('{') {
            let after = skip_balanced(tokens, body_start, '{', '}').min(end);
            if after < end && tokens[after].is_punct(';') {
                after + 1
            } else {
                after
            }
        } else {
            advance_ts_statement(tokens, body_start, end)
        };
        return (true, sig_end, stmt_end);
    }

    let stmt_end = advance_ts_statement(tokens, rhs_start, end);
    (false, tokens[stmt_end.saturating_sub(1)].end, stmt_end)
}

fn parse_ts_import_or_reexport(
    source: &str,
    tokens: &[Token],
    start: usize,
    end: usize,
    line: usize,
) -> (Option<ImportEdge>, usize) {
    let mut i = start + 1;
    let mut names = Vec::new();
    let mut raw_path = String::new();
    let mut in_braces = false;
    let mut skip_alias = false;
    let start_line = tokens[start].line;

    while i < end {
        if tokens[i].is_punct(';') {
            i += 1;
            break;
        }
        if tokens[i].kind == TokenKind::StringLit {
            raw_path = unquote_js_string(tokens[i].text(source));
            i += 1;
            if i < end && tokens[i].is_punct(';') {
                i += 1;
            }
            break;
        }
        if tokens[i].is_punct('{') {
            in_braces = true;
            skip_alias = false;
        } else if tokens[i].is_punct('}') {
            in_braces = false;
            skip_alias = false;
        } else if tokens[i].is_punct(',') {
            skip_alias = false;
        } else if tokens[i].kind == TokenKind::Ident {
            let txt = tokens[i].text(source);
            if txt == "from" {
                if let Some(str_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::StringLit)
                {
                    raw_path = unquote_js_string(str_tok.text(source));
                    i += 2;
                    if i < end && tokens[i].is_punct(';') {
                        i += 1;
                    }
                    break;
                }
            } else if txt == "as" {
                skip_alias = true;
            } else if !skip_alias
                && !matches!(txt, "type" | "default" | "export" | "import")
                && (in_braces || names.is_empty())
            {
                names.push(txt.to_owned());
            }
        }
        // Stop runaway import without semicolon/from on a new top-level keyword line
        if !in_braces
            && tokens[i].line > start_line
            && matches!(
                tokens[i].text(source),
                "export"
                    | "import"
                    | "function"
                    | "class"
                    | "const"
                    | "let"
                    | "var"
                    | "interface"
                    | "type"
            )
        {
            break;
        }
        i += 1;
    }

    let edge = (!raw_path.is_empty()).then_some(ImportEdge {
        raw_path,
        imported_names: names,
        line,
    });
    (edge, i)
}

fn unquote_js_string(s: &str) -> String {
    s.trim_matches(['"', '\'', '`']).to_owned()
}

fn scan_ts_decl_end(tokens: &[Token], mut i: usize, end: usize) -> (usize, usize, usize) {
    let start_line = tokens.get(i).map_or(0, |t| t.line);
    while i < end {
        match tokens[i].kind {
            TokenKind::Punct('(') => i = skip_balanced(tokens, i, '(', ')').min(end),
            TokenKind::Punct('[') => i = skip_balanced(tokens, i, '[', ']').min(end),
            TokenKind::Punct('{') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                let after = skip_balanced(tokens, i, '{', '}').min(end);
                let end_byte = tokens[after.saturating_sub(1)].end;
                return (header_end, after, end_byte);
            }
            TokenKind::Punct(';') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                return (header_end, i + 1, tokens[i].end);
            }
            _ => {
                if tokens[i].line > start_line && i > 0 && tokens[i - 1].is_punct(')') {
                    // ASI-terminated ambient declaration
                    let end_byte = tokens[i - 1].end;
                    return (end_byte, i, end_byte);
                }
                i += 1;
            }
        }
    }
    let end_byte = tokens[end.saturating_sub(1)].end;
    (end_byte, end, end_byte)
}

fn scan_ts_braced_item(
    tokens: &[Token],
    mut i: usize,
    end: usize,
) -> (usize, Option<usize>, usize, usize) {
    while i < end {
        match tokens[i].kind {
            TokenKind::Punct('(') => i = skip_balanced(tokens, i, '(', ')').min(end),
            TokenKind::Punct('[') => i = skip_balanced(tokens, i, '[', ']').min(end),
            TokenKind::Punct('{') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                let after = skip_balanced(tokens, i, '{', '}').min(end);
                let end_byte = tokens[after.saturating_sub(1)].end;
                return (header_end, Some(i), after, end_byte);
            }
            TokenKind::Punct(';') => {
                let header_end = if i > 0 {
                    tokens[i - 1].end
                } else {
                    tokens[i].start
                };
                return (header_end, None, i + 1, tokens[i].end);
            }
            _ => i += 1,
        }
    }
    let end_byte = tokens[end.saturating_sub(1)].end;
    (end_byte, None, end, end_byte)
}

fn skip_ts_group_or_one(tokens: &[Token], i: usize, end: usize) -> usize {
    match tokens[i].kind {
        TokenKind::Punct('(') => skip_balanced(tokens, i, '(', ')').min(end),
        TokenKind::Punct('[') => skip_balanced(tokens, i, '[', ']').min(end),
        TokenKind::Punct('{') => skip_balanced(tokens, i, '{', '}').min(end),
        TokenKind::Punct('<') => skip_balanced_angles(tokens, i).unwrap_or(i + 1).min(end),
        _ => (i + 1).min(end),
    }
}

fn advance_ts_statement(tokens: &[Token], mut i: usize, end: usize) -> usize {
    if i >= end {
        return end;
    }
    let mut last_line = tokens[i].line;
    while i < end {
        // ASI boundary: new line starting with a declaration keyword
        if tokens[i].line > last_line
            && tokens[i].kind == TokenKind::Ident
            && matches!(
                tokens[i].start,
                _ if true
            )
        {
            // Stop before next top-level keyword if previous token wasn't an operator
            if i > 0
                && !matches!(
                    tokens[i - 1].kind,
                    TokenKind::Punct(
                        '=' | ','
                            | '('
                            | '['
                            | '{'
                            | ':'
                            | '+'
                            | '-'
                            | '*'
                            | '/'
                            | '&'
                            | '|'
                            | '?'
                            | '.'
                    ) | TokenKind::FatArrow
                )
            {
                return i;
            }
        }
        last_line = tokens[i].line;
        match tokens[i].kind {
            TokenKind::Punct(';') => return i + 1,
            TokenKind::Punct('{') => {
                let after = skip_balanced(tokens, i, '{', '}').min(end);
                if after < end && tokens[after].is_punct(';') {
                    return after + 1;
                }
                return after;
            }
            TokenKind::Punct('(') => {
                i = skip_balanced(tokens, i, '(', ')').min(end);
                if i > 0 && i <= end {
                    last_line = tokens[i - 1].line;
                }
            }
            TokenKind::Punct('[') => {
                i = skip_balanced(tokens, i, '[', ']').min(end);
                if i > 0 && i <= end {
                    last_line = tokens[i - 1].line;
                }
            }
            _ => i += 1,
        }
    }
    end
}

// ── 3. Python Indentation-Scoped Structural Parser ───────────────────────────

#[derive(Debug, Clone)]
struct PyScope {
    indent: usize,
    sym_idx: usize,
    qname: String,
    kind: SymbolKind,
}

fn parse_python(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
) -> (Vec<SymbolNode>, Vec<ImportEdge>) {
    let mut symbols: Vec<SymbolNode> = Vec::new();
    let mut imports: Vec<ImportEdge> = Vec::new();
    let mut scopes: Vec<PyScope> = Vec::new();

    // Split token stream into logical lines delimited by `TokenKind::PyNewline(indent)`
    let mut lines: Vec<(usize, &[Token])> = Vec::new();
    let mut cur_start: Option<(usize, usize)> = None;
    for (idx, tok) in tokens.iter().enumerate() {
        if let TokenKind::PyNewline(indent) = tok.kind {
            if let Some((prev_ind, prev_start)) = cur_start {
                if prev_start < idx {
                    lines.push((prev_ind, &tokens[prev_start..idx]));
                }
            }
            cur_start = Some((indent, idx + 1));
        }
    }
    if let Some((prev_ind, prev_start)) = cur_start {
        if prev_start < tokens.len() {
            lines.push((prev_ind, &tokens[prev_start..]));
        }
    }

    let mut last_code_end_line = 1usize;
    let mut last_code_end_byte = 0usize;
    let mut pending_decorator_start: Option<(usize, usize)> = None; // (line, byte)

    for (indent, line_toks) in &lines {
        let (Some(&line_first), Some(&line_last)) = (line_toks.first(), line_toks.last()) else {
            continue;
        };

        // Close any active Python blocks with indent >= current line's indent
        while scopes.last().is_some_and(|top| top.indent >= *indent) {
            if let Some(closed) = scopes.pop() {
                let sym = &mut symbols[closed.sym_idx];
                sym.end_line = last_code_end_line.max(sym.start_line);
                sym.end_byte = last_code_end_byte.max(sym.end_byte);
            }
        }

        // Track decorators `@...`
        if line_first.is_punct('@') {
            if pending_decorator_start.is_none() {
                pending_decorator_start = Some((line_first.line, line_first.start));
            }
            last_code_end_line = line_idx.line_of(line_last.end.saturating_sub(1));
            last_code_end_byte = line_last.end;
            continue;
        }

        // `import a, b.c as d`
        if line_first.is_ident(source, "import") {
            pending_decorator_start = None;
            parse_py_import(source, line_toks, &mut imports);
        } else if line_first.is_ident(source, "from") {
            pending_decorator_start = None;
            parse_py_from_import(source, line_toks, &mut imports);
        } else {
            let mut k = 0usize;
            if line_toks[k].is_ident(source, "async") && k + 1 < line_toks.len() {
                k += 1;
            }
            if line_toks[k].is_ident(source, "def") || line_toks[k].is_ident(source, "class") {
                let is_class = line_toks[k].is_ident(source, "class");
                if let Some(name_tok) = line_toks.get(k + 1).filter(|t| t.kind == TokenKind::Ident)
                {
                    let name = name_tok.text(source).to_owned();
                    let (start_line, start_byte) = pending_decorator_start
                        .take()
                        .unwrap_or((line_first.line, line_first.start));
                    // Find header terminating `:` at top-level of this logical line
                    let mut colon_idx = line_toks.len().saturating_sub(1);
                    let mut depth = 0usize;
                    for (idx, t) in line_toks.iter().enumerate().skip(k + 1) {
                        match t.kind {
                            TokenKind::Punct('(' | '[' | '{') => depth += 1,
                            TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                            TokenKind::Punct(':') if depth == 0 => {
                                colon_idx = idx;
                                break;
                            }
                            _ => {}
                        }
                    }
                    let header_end_byte = if colon_idx > 0 && line_toks[colon_idx].is_punct(':') {
                        line_toks[colon_idx - 1].end
                    } else {
                        line_last.end
                    };
                    let sig = normalize_signature(
                        source,
                        line_first.start,
                        header_end_byte,
                        Language::Python,
                    );
                    let parent_scope = scopes.last();
                    let parent = parent_scope.map(|s| s.qname.clone());
                    let qname = qualify(parent.as_deref(), ".", &name);
                    let kind = if is_class {
                        SymbolKind::Class
                    } else if parent_scope.is_some_and(|s| s.kind == SymbolKind::Class) {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    let visibility = if name.starts_with("__") && name.ends_with("__") {
                        Some("dunder".to_owned())
                    } else if name.starts_with('_') {
                        Some("private".to_owned())
                    } else {
                        Some("public".to_owned())
                    };
                    let sym_idx = symbols.len();
                    let def_end_line = line_idx.line_of(line_last.end.saturating_sub(1));
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname.clone(),
                        kind,
                        visibility,
                        parent,
                        start_line,
                        end_line: def_end_line,
                        start_byte,
                        end_byte: line_last.end,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    // Check if single-line body (`def f(): return 1`): if tokens follow `:`, don't push block scope
                    let has_inline_body =
                        line_toks[colon_idx].is_punct(':') && colon_idx + 1 < line_toks.len();
                    if !has_inline_body {
                        scopes.push(PyScope {
                            indent: *indent,
                            sym_idx,
                            qname,
                            kind,
                        });
                    }
                } else {
                    pending_decorator_start = None;
                }
            } else {
                pending_decorator_start = None;
            }
        }

        last_code_end_line = line_idx.line_of(line_last.end.saturating_sub(1));
        last_code_end_byte = line_last.end;
    }

    // Close all remaining open scopes at EOF
    while let Some(closed) = scopes.pop() {
        let sym = &mut symbols[closed.sym_idx];
        sym.end_line = last_code_end_line.max(sym.start_line);
        sym.end_byte = last_code_end_byte.max(sym.end_byte);
    }

    (symbols, imports)
}

fn parse_py_import(source: &str, toks: &[Token], imports: &mut Vec<ImportEdge>) {
    let line = toks[0].line;
    let mut i = 1usize;
    while i < toks.len() {
        let start_p = i;
        i = skip_dotted_ident(toks, i, toks.len());
        let mut path = String::new();
        for tok in &toks[start_p..i] {
            path.push_str(tok.text(source));
        }
        if i < toks.len() && toks[i].is_ident(source, "as") {
            i += 2;
        }
        if !path.is_empty() {
            let leaf = path.rsplit('.').next().unwrap_or(&path).to_owned();
            imports.push(ImportEdge {
                raw_path: path,
                imported_names: vec![leaf],
                line,
            });
        }
        if i < toks.len() && toks[i].is_punct(',') {
            i += 1;
        } else {
            break;
        }
    }
}

fn parse_py_from_import(source: &str, toks: &[Token], imports: &mut Vec<ImportEdge>) {
    let line = toks[0].line;
    let mut i = 1usize;
    let mut raw_path = String::new();
    while i < toks.len() && !toks[i].is_ident(source, "import") {
        if toks[i].kind == TokenKind::Ident
            || toks[i].is_punct('.')
            || toks[i].kind == TokenKind::Ellipsis
        {
            raw_path.push_str(toks[i].text(source));
        }
        i += 1;
    }
    if i >= toks.len() || !toks[i].is_ident(source, "import") {
        return;
    }
    i += 1;
    let mut names = Vec::new();
    let mut skip_alias = false;
    while i < toks.len() {
        if toks[i].is_punct('(') || toks[i].is_punct(')') {
            i += 1;
            continue;
        }
        if toks[i].is_punct(',') {
            skip_alias = false;
            i += 1;
            continue;
        }
        if toks[i].is_ident(source, "as") {
            skip_alias = true;
            i += 1;
            continue;
        }
        if !skip_alias && toks[i].kind == TokenKind::Ident {
            names.push(toks[i].text(source).to_owned());
        }
        i += 1;
    }
    if !raw_path.is_empty() {
        imports.push(ImportEdge {
            raw_path,
            imported_names: names,
            line,
        });
    }
}

// ── 4. Go Structural Parser ──────────────────────────────────────────────────

fn parse_go(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
) -> (Vec<SymbolNode>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut i = 0usize;
    let end = tokens.len();

    while i < end {
        if tokens[i].is_ident(source, "import") {
            let line = tokens[i].line;
            i += 1;
            if i < end && tokens[i].is_punct('(') {
                let after = skip_balanced(tokens, i, '(', ')').min(end);
                for tok in &tokens[i + 1..after.saturating_sub(1)] {
                    if tok.kind == TokenKind::StringLit {
                        let raw = tok.text(source).trim_matches(['"', '`']);
                        if !raw.is_empty() {
                            let leaf = raw.rsplit('/').next().unwrap_or(raw).to_owned();
                            imports.push(ImportEdge {
                                raw_path: raw.to_owned(),
                                imported_names: vec![leaf],
                                line: tok.line,
                            });
                        }
                    }
                }
                i = after;
            } else {
                if i < end && (tokens[i].kind == TokenKind::Ident || tokens[i].is_punct('.')) {
                    i += 1;
                }
                if i < end && tokens[i].kind == TokenKind::StringLit {
                    let raw = tokens[i].text(source).trim_matches(['"', '`']);
                    if !raw.is_empty() {
                        let leaf = raw.rsplit('/').next().unwrap_or(raw).to_owned();
                        imports.push(ImportEdge {
                            raw_path: raw.to_owned(),
                            imported_names: vec![leaf],
                            line,
                        });
                    }
                    i += 1;
                }
            }
            continue;
        }

        if tokens[i].is_ident(source, "func") {
            let start_byte = tokens[i].start;
            let start_line = tokens[i].line;
            let mut j = i + 1;
            let mut receiver: Option<String> = None;

            // Optional method receiver `(r *Server[T])`
            if j < end && tokens[j].is_punct('(') {
                let after_recv = skip_balanced(tokens, j, '(', ')').min(end);
                receiver =
                    extract_go_receiver_type(source, &tokens[j + 1..after_recv.saturating_sub(1)]);
                j = after_recv;
            }

            if let Some(name_tok) = tokens.get(j).filter(|t| t.kind == TokenKind::Ident) {
                let name = name_tok.text(source).to_owned();
                let mut k = j + 1;
                // Optional Go 1.18+ type params `[T any]`
                if k < end && tokens[k].is_punct('[') {
                    k = skip_balanced(tokens, k, '[', ']').min(end);
                }
                // Parameters `(...)`
                if k < end && tokens[k].is_punct('(') {
                    k = skip_balanced(tokens, k, '(', ')').min(end);
                }
                // Return type(s) up to `{` or next line
                while k < end && !tokens[k].is_punct('{') {
                    if tokens[k].is_punct('(') {
                        k = skip_balanced(tokens, k, '(', ')').min(end);
                    } else if tokens[k].is_punct('[') {
                        k = skip_balanced(tokens, k, '[', ']').min(end);
                    } else if tokens[k].line > name_tok.line
                        && tokens[k].kind == TokenKind::Ident
                        && matches!(tokens[k].text(source), "func" | "type" | "const" | "var")
                    {
                        break;
                    } else {
                        k += 1;
                    }
                }
                let header_end = if k > i {
                    tokens[k - 1].end
                } else {
                    name_tok.end
                };
                let (next_i, end_byte) = if k < end && tokens[k].is_punct('{') {
                    let after = skip_balanced(tokens, k, '{', '}').min(end);
                    (after, tokens[after.saturating_sub(1)].end)
                } else {
                    (k, header_end)
                };
                let sig = normalize_signature(source, start_byte, header_end, Language::Go);
                let visibility = if name.chars().next().is_some_and(char::is_uppercase) {
                    Some("exported".to_owned())
                } else {
                    Some("unexported".to_owned())
                };
                let (kind, qname) = match &receiver {
                    Some(recv) => (SymbolKind::Method, format!("{recv}.{name}")),
                    None => (SymbolKind::Function, name.clone()),
                };
                symbols.push(SymbolNode {
                    name,
                    qualified_name: qname,
                    kind,
                    visibility,
                    parent: receiver,
                    start_line,
                    end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                    start_byte,
                    end_byte,
                    name_line: name_tok.line,
                    name_col: name_tok.col,
                    signature: sig,
                });
                i = next_i;
                continue;
            }
        }

        if tokens[i].is_ident(source, "type") {
            let start_byte = tokens[i].start;
            let start_line = tokens[i].line;
            if i + 1 < end && tokens[i + 1].is_punct('(') {
                let after = skip_balanced(tokens, i + 1, '(', ')').min(end);
                parse_go_type_specs(
                    source,
                    tokens,
                    line_idx,
                    i + 2,
                    after.saturating_sub(1),
                    &mut symbols,
                );
                i = after;
                continue;
            } else if i + 1 < end && tokens[i + 1].kind == TokenKind::Ident {
                let next_i = parse_go_single_type_spec(
                    source,
                    tokens,
                    line_idx,
                    start_byte,
                    start_line,
                    i + 1,
                    end,
                    &mut symbols,
                );
                i = next_i;
                continue;
            }
        }

        if tokens[i].is_ident(source, "const") || tokens[i].is_ident(source, "var") {
            let kind = if tokens[i].is_ident(source, "const") {
                SymbolKind::Const
            } else {
                SymbolKind::Variable
            };
            let kw_start = tokens[i].start;
            if i + 1 < end && tokens[i + 1].is_punct('(') {
                let after = skip_balanced(tokens, i + 1, '(', ')').min(end);
                parse_go_val_specs(
                    source,
                    tokens,
                    line_idx,
                    i + 2,
                    after.saturating_sub(1),
                    kind,
                    &mut symbols,
                );
                i = after;
                continue;
            } else if let Some(name_tok) = tokens.get(i + 1).filter(|t| t.kind == TokenKind::Ident)
            {
                let name = name_tok.text(source).to_owned();
                let mut k = i + 2;
                let line = name_tok.line;
                while k < end && tokens[k].line == line {
                    if tokens[k].is_punct('{') {
                        k = skip_balanced(tokens, k, '{', '}').min(end);
                    } else if tokens[k].is_punct('(') {
                        k = skip_balanced(tokens, k, '(', ')').min(end);
                    } else {
                        k += 1;
                    }
                }
                let end_byte = tokens[k.saturating_sub(1)].end;
                let sig = normalize_signature(source, kw_start, end_byte, Language::Go);
                let visibility = if name.chars().next().is_some_and(char::is_uppercase) {
                    Some("exported".to_owned())
                } else {
                    Some("unexported".to_owned())
                };
                symbols.push(SymbolNode {
                    name: name.clone(),
                    qualified_name: name,
                    kind,
                    visibility,
                    parent: None,
                    start_line: line,
                    end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                    start_byte: kw_start,
                    end_byte,
                    name_line: name_tok.line,
                    name_col: name_tok.col,
                    signature: sig,
                });
                i = k;
                continue;
            }
        }

        if tokens[i].is_punct('{') {
            i = skip_balanced(tokens, i, '{', '}').min(end);
        } else {
            i += 1;
        }
    }

    (symbols, imports)
}

fn extract_go_receiver_type(source: &str, recv_toks: &[Token]) -> Option<String> {
    let mut last_ident: Option<&str> = None;
    let mut i = 0usize;
    while i < recv_toks.len() {
        if recv_toks[i].is_punct('[') {
            i = skip_balanced(recv_toks, i, '[', ']');
            continue;
        }
        if recv_toks[i].kind == TokenKind::Ident {
            last_ident = Some(recv_toks[i].text(source));
        }
        i += 1;
    }
    last_ident.map(str::to_owned)
}

fn parse_go_type_specs(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    mut i: usize,
    end: usize,
    symbols: &mut Vec<SymbolNode>,
) {
    while i < end {
        if tokens[i].kind == TokenKind::Ident {
            i = parse_go_single_type_spec(
                source,
                tokens,
                line_idx,
                tokens[i].start,
                tokens[i].line,
                i,
                end,
                symbols,
            );
        } else {
            i += 1;
        }
    }
}

fn parse_go_single_type_spec(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    start_byte: usize,
    start_line: usize,
    name_idx: usize,
    end: usize,
    symbols: &mut Vec<SymbolNode>,
) -> usize {
    let name_tok = tokens[name_idx];
    let name = name_tok.text(source).to_owned();
    let mut k = name_idx + 1;
    if k < end && tokens[k].is_punct('[') {
        k = skip_balanced(tokens, k, '[', ']').min(end);
    }
    let kind = if k < end && tokens[k].is_ident(source, "struct") {
        SymbolKind::Struct
    } else if k < end && tokens[k].is_ident(source, "interface") {
        SymbolKind::Interface
    } else {
        SymbolKind::TypeAlias
    };
    let header_end;
    let end_byte;
    let next_i;
    if matches!(kind, SymbolKind::Struct | SymbolKind::Interface) {
        header_end = tokens[k].end;
        k += 1;
        if k < end && tokens[k].is_punct('{') {
            let after = skip_balanced(tokens, k, '{', '}').min(end);
            end_byte = tokens[after.saturating_sub(1)].end;
            next_i = after;
        } else {
            end_byte = header_end;
            next_i = k;
        }
    } else {
        let line = name_tok.line;
        while k < end && tokens[k].line == line {
            if tokens[k].is_punct('{') {
                k = skip_balanced(tokens, k, '{', '}').min(end);
            } else {
                k += 1;
            }
        }
        end_byte = tokens[k.saturating_sub(1)].end;
        header_end = end_byte;
        next_i = k;
    }
    let sig = normalize_signature(source, start_byte, header_end, Language::Go);
    let visibility = if name.chars().next().is_some_and(char::is_uppercase) {
        Some("exported".to_owned())
    } else {
        Some("unexported".to_owned())
    };
    symbols.push(SymbolNode {
        name: name.clone(),
        qualified_name: name,
        kind,
        visibility,
        parent: None,
        start_line,
        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
        start_byte,
        end_byte,
        name_line: name_tok.line,
        name_col: name_tok.col,
        signature: sig,
    });
    next_i
}

fn parse_go_val_specs(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    mut i: usize,
    end: usize,
    kind: SymbolKind,
    symbols: &mut Vec<SymbolNode>,
) {
    while i < end {
        let line = tokens[i].line;
        if tokens[i].kind == TokenKind::Ident {
            let name_tok = tokens[i];
            let name = name_tok.text(source).to_owned();
            let mut k = i + 1;
            while k < end && tokens[k].line == line {
                if tokens[k].is_punct('{') {
                    k = skip_balanced(tokens, k, '{', '}').min(end);
                } else if tokens[k].is_punct('(') {
                    k = skip_balanced(tokens, k, '(', ')').min(end);
                } else {
                    k += 1;
                }
            }
            let end_byte = tokens[k.saturating_sub(1)].end;
            let sig = normalize_signature(source, name_tok.start, end_byte, Language::Go);
            let visibility = if name.chars().next().is_some_and(char::is_uppercase) {
                Some("exported".to_owned())
            } else {
                Some("unexported".to_owned())
            };
            symbols.push(SymbolNode {
                name: name.clone(),
                qualified_name: name,
                kind,
                visibility,
                parent: None,
                start_line: line,
                end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                start_byte: name_tok.start,
                end_byte,
                name_line: name_tok.line,
                name_col: name_tok.col,
                signature: sig,
            });
            i = k;
        } else {
            i += 1;
        }
    }
}

// ── 5. C / C++ / Java / Kotlin / C# / Swift Structural Parser ────────────────

fn parse_clike(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    flavor: CLikeFlavor,
) -> (Vec<SymbolNode>, Vec<ImportEdge>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    parse_clike_block(
        source,
        tokens,
        line_idx,
        flavor,
        0,
        tokens.len(),
        None,
        false,
        &mut symbols,
        &mut imports,
    );
    (symbols, imports)
}

fn parse_clike_block(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    flavor: CLikeFlavor,
    mut i: usize,
    end: usize,
    parent: Option<&str>,
    in_type_body: bool,
    symbols: &mut Vec<SymbolNode>,
    imports: &mut Vec<ImportEdge>,
) {
    let lang = Language::CLike(flavor);
    let sep = match flavor {
        CLikeFlavor::CCpp => "::",
        _ => ".",
    };

    while i < end {
        if tokens[i].is_punct(';') {
            i += 1;
            continue;
        }

        // C/C++ `#include <foo>` or `#include "bar"`
        if tokens[i].kind == TokenKind::Preprocessor {
            let raw = tokens[i].text(source).trim();
            if let Some(rest) = raw.strip_prefix('#').map(str::trim_start) {
                if let Some(inc) = rest.strip_prefix("include").map(str::trim_start) {
                    let target = inc
                        .trim_start_matches(['<', '"'])
                        .split(['>', '"'])
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !target.is_empty() {
                        let leaf = target.rsplit('/').next().unwrap_or(target).to_owned();
                        imports.push(ImportEdge {
                            raw_path: target.to_owned(),
                            imported_names: vec![leaf],
                            line: tokens[i].line,
                        });
                    }
                }
            }
            i += 1;
            continue;
        }

        // Java / Kotlin / Swift `import ...` and C# `using ...;`
        if (tokens[i].is_ident(source, "import")
            && matches!(
                flavor,
                CLikeFlavor::Java | CLikeFlavor::Kotlin | CLikeFlavor::Swift
            ))
            || (tokens[i].is_ident(source, "using")
                && matches!(flavor, CLikeFlavor::CSharp)
                && !in_type_body
                && tokens
                    .get(i + 1)
                    .is_some_and(|t| t.kind == TokenKind::Ident))
        {
            let line = tokens[i].line;
            let start_line = line;
            i += 1;
            if i < end && tokens[i].is_ident(source, "static") {
                i += 1;
            }
            let mut path = String::new();
            while i < end && !tokens[i].is_punct(';') {
                if tokens[i].line > start_line
                    && matches!(flavor, CLikeFlavor::Kotlin | CLikeFlavor::Swift)
                {
                    break;
                }
                if tokens[i].kind == TokenKind::Ident
                    || tokens[i].is_punct('.')
                    || tokens[i].is_punct('*')
                {
                    path.push_str(tokens[i].text(source));
                } else {
                    break;
                }
                i += 1;
            }
            if i < end && tokens[i].is_punct(';') {
                i += 1;
            }
            if !path.is_empty() {
                let leaf = path.rsplit('.').next().unwrap_or(&path);
                let imported_names = if leaf == "*" {
                    Vec::new()
                } else {
                    vec![leaf.to_owned()]
                };
                imports.push(ImportEdge {
                    raw_path: path,
                    imported_names,
                    line,
                });
            }
            continue;
        }

        // Java/Kotlin/C# annotations `@Override`, `[Attribute]`
        if tokens[i].is_punct('@') {
            i = skip_dotted_ident(tokens, i + 1, end);
            if i < end && tokens[i].is_punct('(') {
                i = skip_balanced(tokens, i, '(', ')').min(end);
            }
            continue;
        }
        if matches!(flavor, CLikeFlavor::CSharp) && tokens[i].is_punct('[') {
            i = skip_balanced(tokens, i, '[', ']').min(end);
            continue;
        }

        // C++ visibility labels inside class/struct: `public:`, `private:`, `protected:`
        if matches!(flavor, CLikeFlavor::CCpp)
            && tokens[i].kind == TokenKind::Ident
            && matches!(tokens[i].text(source), "public" | "private" | "protected")
            && tokens.get(i + 1).is_some_and(|t| t.is_punct(':'))
        {
            i += 2;
            continue;
        }

        let item_start_idx = i;
        let item_start_byte = tokens[i].start;
        let item_start_line = tokens[i].line;
        let mut visibility: Option<String> = None;

        // Collect leading modifiers / `template<...>`
        while i < end {
            if tokens[i].is_ident(source, "template") {
                i += 1;
                if i < end && tokens[i].is_punct('<') {
                    i = skip_balanced_angles(tokens, i).unwrap_or(i + 1).min(end);
                }
                continue;
            }
            if tokens[i].kind == TokenKind::Ident {
                let txt = tokens[i].text(source);
                if matches!(
                    txt,
                    "public" | "private" | "protected" | "internal" | "fileprivate" | "open"
                ) {
                    visibility = Some(txt.to_owned());
                    i += 1;
                    continue;
                }
                if matches!(
                    txt,
                    "static"
                        | "final"
                        | "abstract"
                        | "virtual"
                        | "inline"
                        | "constexpr"
                        | "explicit"
                        | "override"
                        | "extern"
                        | "async"
                        | "suspend"
                        | "sealed"
                        | "data"
                        | "partial"
                        | "readonly"
                        | "synchronized"
                        | "native"
                        | "mutating"
                        | "nonmutating"
                ) {
                    i += 1;
                    if txt == "extern" && i < end && tokens[i].kind == TokenKind::StringLit {
                        i += 1;
                    }
                    continue;
                }
            }
            break;
        }
        if i >= end {
            break;
        }

        let kw = if tokens[i].kind == TokenKind::Ident {
            tokens[i].text(source)
        } else {
            ""
        };

        // Container declarations: namespace / class / struct / enum / interface / protocol / record / object / extension
        let container_kind = match kw {
            "namespace" => Some(SymbolKind::Namespace),
            "class" | "record" | "object" => Some(SymbolKind::Class),
            "struct" => Some(SymbolKind::Struct),
            "enum" => Some(SymbolKind::Enum),
            "interface" | "protocol" => Some(SymbolKind::Interface),
            "extension" => Some(SymbolKind::Impl),
            _ => None,
        };

        if let Some(kind) = container_kind {
            let mut name_idx = i + 1;
            // C++ `enum class Foo` / `enum struct Foo`
            if kw == "enum"
                && tokens
                    .get(name_idx)
                    .is_some_and(|t| t.is_ident(source, "class") || t.is_ident(source, "struct"))
            {
                name_idx += 1;
            }
            if let Some(name_tok) = tokens.get(name_idx).filter(|t| t.kind == TokenKind::Ident) {
                // Collect qualified name for `namespace a::b` or `namespace A.B`
                let mut name = name_tok.text(source).to_owned();
                let mut scan = name_idx + 1;
                while scan + 1 < end
                    && (tokens[scan].kind == TokenKind::DoubleColon || tokens[scan].is_punct('.'))
                    && tokens[scan + 1].kind == TokenKind::Ident
                {
                    name.push_str(tokens[scan].text(source));
                    name.push_str(tokens[scan + 1].text(source));
                    scan += 2;
                }
                let (header_end, brace_open, body_end, end_byte) =
                    scan_rust_item_with_body(tokens, scan, end);
                if let Some(open_idx) = brace_open {
                    let sig = normalize_signature(source, item_start_byte, header_end, lang);
                    let qname = qualify(parent, sep, &name);
                    symbols.push(SymbolNode {
                        name,
                        qualified_name: qname.clone(),
                        kind,
                        visibility,
                        parent: parent.map(str::to_owned),
                        start_line: item_start_line,
                        end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                        start_byte: item_start_byte,
                        end_byte,
                        name_line: name_tok.line,
                        name_col: name_tok.col,
                        signature: sig,
                    });
                    if kind != SymbolKind::Enum {
                        parse_clike_block(
                            source,
                            tokens,
                            line_idx,
                            flavor,
                            open_idx + 1,
                            body_end.saturating_sub(1),
                            Some(&qname),
                            kind != SymbolKind::Namespace,
                            symbols,
                            imports,
                        );
                    }
                    i = body_end;
                    continue;
                }
            }
        }

        // Kotlin `fun` / Swift `func` / Swift `init`
        if (matches!(flavor, CLikeFlavor::Kotlin) && kw == "fun")
            || (matches!(flavor, CLikeFlavor::Swift) && matches!(kw, "func" | "init"))
        {
            let mut j = if kw == "init" { i } else { i + 1 };
            if j < end && tokens[j].is_punct('<') {
                j = skip_balanced_angles(tokens, j).unwrap_or(j + 1).min(end);
            }
            let name_end = skip_dotted_ident(tokens, j, end);
            let name_tok_opt = if name_end > j && tokens[name_end - 1].kind == TokenKind::Ident {
                Some(tokens[name_end - 1])
            } else {
                None
            };
            j = name_end;
            if let Some(name_tok) = name_tok_opt {
                let name = name_tok.text(source).to_owned();
                let (header_end, body_end, end_byte) = scan_rust_decl_end(tokens, j, end);
                let sig = normalize_signature(source, item_start_byte, header_end, lang);
                let kind = if in_type_body {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                let qname = qualify(parent, sep, &name);
                symbols.push(SymbolNode {
                    name,
                    qualified_name: qname,
                    kind,
                    visibility,
                    parent: parent.map(str::to_owned),
                    start_line: item_start_line,
                    end_line: line_idx.line_of(end_byte.saturating_sub(1)),
                    start_byte: item_start_byte,
                    end_byte,
                    name_line: name_tok.line,
                    name_col: name_tok.col,
                    signature: sig,
                });
                i = body_end;
                continue;
            }
        }

        // C / C++ / Java / C# function or method definition: `[ret_type] [Class::]name(...) ... { ... }`
        if let Some((sym, next_i)) = try_parse_clike_function(
            source,
            tokens,
            line_idx,
            lang,
            sep,
            item_start_idx,
            i,
            end,
            parent,
            in_type_body,
            visibility,
        ) {
            symbols.push(sym);
            i = next_i;
            continue;
        }

        // Fallback advance
        if tokens[i].is_punct('{') {
            i = skip_balanced(tokens, i, '{', '}').min(end);
        } else {
            i = advance_past_rust_item(tokens, i, end);
            if i == item_start_idx {
                i += 1;
            }
        }
    }
}

fn try_parse_clike_function(
    source: &str,
    tokens: &[Token],
    line_idx: &LineIndex,
    lang: Language,
    sep: &str,
    item_start_idx: usize,
    scan_start: usize,
    end: usize,
    parent: Option<&str>,
    in_type_body: bool,
    visibility: Option<String>,
) -> Option<(SymbolNode, usize)> {
    // Scan forward to `(` before `;`, `=`, or `{`
    let mut j = scan_start;
    let mut paren_idx: Option<usize> = None;
    let mut name_tok_idx: Option<usize> = None;
    let mut owner_prefix: Option<String> = None;

    while j < end {
        match tokens[j].kind {
            TokenKind::Punct(';') | TokenKind::Punct('=') | TokenKind::Punct('{') => return None,
            TokenKind::Punct('<') => {
                j = skip_balanced_angles(tokens, j).unwrap_or(j + 1).min(end);
            }
            TokenKind::Punct('(') => {
                paren_idx = Some(j);
                break;
            }
            TokenKind::DoubleColon => {
                if let Some(prev_idx) = name_tok_idx {
                    let prev_txt = tokens[prev_idx].text(source);
                    owner_prefix = Some(match owner_prefix {
                        Some(p) => format!("{p}::{prev_txt}"),
                        None => prev_txt.to_owned(),
                    });
                }
                j += 1;
            }
            TokenKind::Ident => {
                name_tok_idx = Some(j);
                j += 1;
            }
            _ => j += 1,
        }
    }

    let p_idx = paren_idx?;
    let n_idx = name_tok_idx?;
    let name_tok = tokens[n_idx];
    let name = name_tok.text(source);
    if is_keyword(name, lang) {
        return None;
    }

    let after_params = skip_balanced(tokens, p_idx, '(', ')').min(end);
    // Scan qualifiers (`const`, `noexcept`, `override`, `throws ...`, C++ `: init(...)`) until `{` or `;`
    let mut k = after_params;
    let mut brace_idx: Option<usize> = None;
    while k < end {
        match tokens[k].kind {
            TokenKind::Punct('{') => {
                brace_idx = Some(k);
                break;
            }
            TokenKind::Punct(';') => {
                // Only record semicolon-terminated method declarations inside interfaces/classes (not random prototypes/calls)
                return None;
            }
            TokenKind::Punct('(') => k = skip_balanced(tokens, k, '(', ')').min(end),
            TokenKind::Punct('<') => k = skip_balanced_angles(tokens, k).unwrap_or(k + 1).min(end),
            _ => k += 1,
        }
    }

    let open_brace = brace_idx?;
    let after_body = skip_balanced(tokens, open_brace, '{', '}').min(end);
    let start_byte = tokens[item_start_idx].start;
    let start_line = tokens[item_start_idx].line;
    let header_end = tokens[open_brace - 1].end;
    let end_byte = tokens[after_body.saturating_sub(1)].end;
    let sig = normalize_signature(source, start_byte, header_end, lang);

    let effective_parent = match (parent, owner_prefix.as_deref()) {
        (Some(p), Some(o)) => Some(format!("{p}{sep}{o}")),
        (Some(p), None) => Some(p.to_owned()),
        (None, Some(o)) => Some(o.to_owned()),
        (None, None) => None,
    };
    let kind = if in_type_body || owner_prefix.is_some() {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };
    let qname = qualify(effective_parent.as_deref(), sep, name);

    Some((
        SymbolNode {
            name: name.to_owned(),
            qualified_name: qname,
            kind,
            visibility,
            parent: effective_parent,
            start_line,
            end_line: line_idx.line_of(end_byte.saturating_sub(1)),
            start_byte,
            end_byte,
            name_line: name_tok.line,
            name_col: name_tok.col,
            signature: sig,
        },
        after_body,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_ast_parses_impl_trait_multiline_generics_nested_methods_and_ignores_strings_comments() {
        let src = r##"
use std::collections::{BTreeMap, HashMap as Map};
use crate::engine::tools::fs_ops::{resolve_confined_path, atomic_write_file};

/* Outer block comment
   /* nested comment: pub fn fake_nested() {} */
   pub struct FakeCommentStruct {}
*/

// pub fn fake_line_comment() {}

pub struct Ledger<T: Clone>
where
    T: Send + 'static,
{
    items: BTreeMap<String, T>,
}

impl<T: Clone + Send + 'static> Display
    for Ledger<T>
where
    T: std::fmt::Debug,
{
    pub fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let raw = r#"pub fn fake_inside_raw_string() {} FakeSymbolRef"#;
        let ch = '\'';
        let _ = (raw, ch, resolve_confined_path);
        Ok(())
    }
}

macro_rules! define_metric {
    ($name:ident) => {
        pub const $name: usize = 1;
    };
}
"##;
        let parsed = parse_file(src, Language::Rust);
        let names: Vec<&str> = parsed.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Ledger"), "missing Ledger: {names:?}");
        assert!(names.contains(&"fmt"), "missing fmt: {names:?}");
        assert!(
            names.contains(&"define_metric"),
            "missing define_metric: {names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("fake") || n.starts_with("Fake")),
            "comments/strings leaked into symbols: {names:?}"
        );

        let impl_sym = parsed
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Impl)
            .expect("impl block extracted");
        assert_eq!(impl_sym.qualified_name, "impl Display for Ledger");
        assert!(impl_sym.end_line > impl_sym.start_line);

        let fmt_sym = parsed
            .symbols
            .iter()
            .find(|s| s.name == "fmt")
            .expect("nested fmt method extracted");
        assert_eq!(fmt_sym.kind, SymbolKind::Method);
        assert_eq!(fmt_sym.parent.as_deref(), Some("impl Display for Ledger"));
        assert_eq!(fmt_sym.qualified_name, "<Ledger as Display>::fmt");
        assert!(
            fmt_sym
                .signature
                .contains("pub fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result"),
            "multiline signature not normalized: {}",
            fmt_sym.signature
        );

        // References must NOT contain FakeSymbolRef from raw string!
        assert!(
            !parsed.references.iter().any(|r| r.name == "FakeSymbolRef"),
            "raw string leaked into references"
        );
        assert!(
            parsed
                .references
                .iter()
                .any(|r| r.name == "resolve_confined_path"),
            "real reference missing"
        );

        // Imports extracted cleanly
        assert!(
            parsed
                .imports
                .iter()
                .any(|e| e.raw_path == "crate::engine::tools::fs_ops"
                    && e.imported_names
                        .contains(&"resolve_confined_path".to_owned())
                    && e.imported_names.contains(&"atomic_write_file".to_owned())),
            "imports missing: {:?}",
            parsed.imports
        );
    }

    #[test]
    fn typescript_tsx_ast_handles_classes_arrows_templates_jsx_and_imports() {
        let src = r#"
import { computeScore, type Metric } from "./metrics";
import React from "react";

export interface PanelProps {
    title: string;
}

export class MetricsController {
    private cache = new Map<string, number>();

    async loadScore(id: string): Promise<number> {
        const msg = `don't break ${computeScore(id)} function fakeInTemplate() {}`;
        const re = /class\s+FakeRegex/gi;
        return this.cache.get(id) ?? 0;
    }

    onReset = (force: boolean) => {
        this.cache.clear();
    };
}

export const ScoreCard = ({ title }: PanelProps) => {
    return (
        <div className="card">
            <p>User's score: {title}</p>
        </div>
    );
};
"#;
        let parsed = parse_file(src, Language::TypeScript);
        let names: Vec<&str> = parsed.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"PanelProps"), "{names:?}");
        assert!(names.contains(&"MetricsController"), "{names:?}");
        assert!(names.contains(&"loadScore"), "{names:?}");
        assert!(names.contains(&"onReset"), "{names:?}");
        assert!(names.contains(&"ScoreCard"), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|n| n.contains("fake") || n.contains("Fake")),
            "template/regex leaked: {names:?}"
        );

        let load_score = parsed
            .symbols
            .iter()
            .find(|s| s.name == "loadScore")
            .unwrap();
        assert_eq!(load_score.kind, SymbolKind::Method);
        assert_eq!(load_score.qualified_name, "MetricsController.loadScore");

        let on_reset = parsed.symbols.iter().find(|s| s.name == "onReset").unwrap();
        assert_eq!(on_reset.kind, SymbolKind::Method);
        assert_eq!(on_reset.qualified_name, "MetricsController.onReset");

        // Template `${computeScore(id)}` call must be captured!
        assert!(
            parsed
                .references
                .iter()
                .any(|r| r.name == "computeScore" && r.is_call),
            "call inside template expression missing"
        );
        assert!(
            !parsed.references.iter().any(|r| r.name == "fakeInTemplate"),
            "template string text leaked into references"
        );
        assert!(
            parsed.imports.iter().any(|e| e.raw_path == "./metrics"
                && e.imported_names.contains(&"computeScore".to_owned())),
            "TS import missing: {:?}",
            parsed.imports
        );
    }

    #[test]
    fn python_ast_tracks_indentation_nesting_decorators_and_triple_quotes() {
        let src = r#"
from pkg.core import (
    Engine,
    run_kernel as rk,
)
import os.path

class Pipeline:
    """
    def fake_in_docstring():
        pass
    """

    @staticmethod
    def build(
        name: str,
        retries: int = 3,
    ) -> "Pipeline":
        return Pipeline()

    async def execute(self, payload):
        return rk(payload)

def top_helper():
    return Pipeline.build("demo")
"#;
        let parsed = parse_file(src, Language::Python);
        let names: Vec<&str> = parsed.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Pipeline", "build", "execute", "top_helper"]);

        let pipe = &parsed.symbols[0];
        let build = &parsed.symbols[1];
        let exec = &parsed.symbols[2];
        let helper = &parsed.symbols[3];
        assert_eq!(pipe.kind, SymbolKind::Class);
        assert_eq!(build.kind, SymbolKind::Method);
        assert_eq!(build.qualified_name, "Pipeline.build");
        assert_eq!(exec.kind, SymbolKind::Method);
        assert_eq!(exec.qualified_name, "Pipeline.execute");
        assert_eq!(helper.kind, SymbolKind::Function);
        assert!(helper.parent.is_none());
        assert!(pipe.end_line >= exec.end_line && pipe.end_line < helper.start_line);
        assert!(
            !parsed
                .references
                .iter()
                .any(|r| r.name == "fake_in_docstring"),
            "docstring leaked into references"
        );
        assert!(parsed
            .imports
            .iter()
            .any(|e| e.raw_path == "pkg.core" && e.imported_names.contains(&"Engine".to_owned())));
    }

    #[test]
    fn go_and_clike_ast_extract_receivers_namespaces_and_methods() {
        let go_src = r#"
package engine

import (
    "context"
    "pkg/store"
)

type Server struct {
    addr string
}

func (s *Server) Start(ctx context.Context) error {
    return store.Boot(ctx)
}

func NewServer(addr string) *Server {
    return &Server{addr: addr}
}
"#;
        let go = parse_file(go_src, Language::Go);
        let start = go.symbols.iter().find(|s| s.name == "Start").unwrap();
        assert_eq!(start.kind, SymbolKind::Method);
        assert_eq!(start.qualified_name, "Server.Start");
        assert_eq!(start.parent.as_deref(), Some("Server"));
        assert!(go.imports.iter().any(|e| e.raw_path == "pkg/store"));

        let cpp_src = r#"
#include <vector>
#include "core/ledger.hpp"

namespace tofu {
class Engine {
public:
    void run(int step) {
        step_internal(step);
    }
};
}
"#;
        let cpp = parse_file(cpp_src, Language::CLike(CLikeFlavor::CCpp));
        let run_m = cpp.symbols.iter().find(|s| s.name == "run").unwrap();
        assert_eq!(run_m.kind, SymbolKind::Method);
        assert_eq!(run_m.qualified_name, "tofu::Engine::run");
        assert!(cpp.imports.iter().any(|e| e.raw_path == "core/ledger.hpp"));
    }
}
