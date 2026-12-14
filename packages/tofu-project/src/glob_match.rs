//! Model-facing file globs matching ripgrep `--iglob` / `globset` dialect.
//!
//! Pure-Rust port of `packages/tofu-project/src`.

use std::collections::BTreeSet;

use crate::error::{ProjectError, ProjectResult};

const SLASH: u8 = b'/';
const FNMATCH_SPECIAL: &str = "*?[\\";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Prefix,
    Infix,
    Suffix,
}

#[derive(Debug, Clone)]
enum Token {
    Lit(char),
    Any,
    Class {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
    Star(String),
    Tree {
        source: String,
        kind: TreeKind,
    },
    Group(Vec<Vec<Token>>),
}

#[derive(Debug, Clone)]
enum Step {
    Literal(Vec<u8>),
    Byte(usize),
    Star,
    Prefix,
    Infix,
    Suffix,
    Literals(Vec<Vec<u8>>),
    Group(Vec<Vec<Step>>),
}

#[derive(Debug, Clone)]
pub struct ProjectGlob {
    pub glob: String,
    pub anchored: bool,
    pub name_only: bool,
    tokens: Vec<Token>,
    fold: bool,
    prefixes: Vec<Vec<u8>>,
    suffixes: Vec<Vec<u8>>,
    suffix_decides: bool,
    everything: bool,
    steps: Vec<Step>,
    tables: Vec<[bool; 256]>,
}

fn parse_class(chars: &[char], start: usize, tokens: &mut Vec<Token>) -> ProjectResult<usize> {
    let mut index = start + 1;
    let negated = index < chars.len() && matches!(chars[index], '!' | '^');
    if negated {
        index += 1;
    }
    let mut ranges: Vec<(char, char)> = Vec::new();
    let mut first = true;
    let mut in_range = false;
    loop {
        if index >= chars.len() {
            return Err(ProjectError::glob_pattern(
                "unclosed character class: add the missing ']' or match a literal '[' with '[[]'",
            ));
        }
        let ch = chars[index];
        index += 1;
        if ch == ']' && !first {
            break;
        }
        if ch == '-' && !first && !in_range {
            in_range = true;
        } else if in_range {
            let low = ranges.last().expect("range start").0;
            if ch < low {
                return Err(ProjectError::glob_pattern(format!(
                    "character range '{low}-{ch}' runs backwards: write '{ch}-{low}'"
                )));
            }
            if let Some(last) = ranges.last_mut() {
                last.1 = ch;
            }
            in_range = false;
        } else {
            ranges.push((ch, ch));
        }
        first = false;
    }
    if in_range {
        ranges.push(('-', '-'));
    }
    tokens.push(Token::Class { ranges, negated });
    Ok(index)
}

fn parse_star(
    chars: &[char],
    index: usize,
    tokens: &mut Vec<Token>,
    prev: Option<char>,
    in_group: bool,
) -> (usize, Option<char>) {
    if chars.get(index + 1) != Some(&'*') {
        tokens.push(Token::Star("*".into()));
        return (index + 1, Some('*'));
    }
    let after = chars.get(index + 2).copied();
    if tokens.is_empty() {
        if after.is_none() || after == Some('/') {
            let end = index + 2 + usize::from(after.is_some());
            let source: String = chars[index..end].iter().collect();
            tokens.push(Token::Tree {
                source,
                kind: TreeKind::Prefix,
            });
            return (end, after.or(Some('*')));
        }
        tokens.push(Token::Star("**".into()));
        return (index + 2, Some('*'));
    }
    if prev != Some('/') {
        tokens.push(Token::Star("**".into()));
        return (index + 2, Some('*'));
    }
    let (mut tree, end, next_prev) =
        if after.is_none() || (in_group && matches!(after, Some(',') | Some('}'))) {
            (TreeKind::Suffix, index + 2, Some('*'))
        } else if after == Some('/') {
            (TreeKind::Infix, index + 3, Some('/'))
        } else {
            tokens.push(Token::Star("**".into()));
            return (index + 2, Some('*'));
        };
    if let Some(Token::Tree {
        kind: prev_kind @ (TreeKind::Prefix | TreeKind::Suffix),
        ..
    }) = tokens.pop()
    {
        tree = prev_kind;
    }
    let source: String = chars[index - 1..end].iter().collect();
    tokens.push(Token::Tree { source, kind: tree });
    (end, next_prev)
}

fn check_group(source: &str, branches: &[Vec<Token>]) -> ProjectResult<()> {
    if branches.iter().any(Vec::is_empty) {
        return Err(ProjectError::glob_pattern(format!(
            "brace group '{source}' has an empty alternative, which ripgrep ignores: list every alternative in full, e.g. '{{name,name.js}}' instead of 'name{{,.js}}'"
        )));
    }
    if branches.len() < 2 {
        return Err(ProjectError::glob_pattern(format!(
            "brace group '{source}' needs two or more comma-separated alternatives; match literal braces with '[{{]' and '[}}]'"
        )));
    }
    Ok(())
}

fn current_tokens<'a>(
    root: &'a mut Vec<Token>,
    groups: &'a mut [(Vec<Vec<Token>>, usize)],
) -> &'a mut Vec<Token> {
    if let Some((branches, _)) = groups.last_mut() {
        branches.last_mut().expect("active branch")
    } else {
        root
    }
}

fn parse_tokens(glob: &str) -> ProjectResult<Vec<Token>> {
    let chars: Vec<char> = glob.chars().collect();
    let mut root: Vec<Token> = Vec::new();
    let mut groups: Vec<(Vec<Vec<Token>>, usize)> = Vec::new();
    let mut prev: Option<char> = None;
    let mut index = 0;

    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' {
            if index + 1 == chars.len() {
                return Err(ProjectError::glob_pattern(
                    "trailing '\\' escapes nothing: match a literal backslash with '[\\]'",
                ));
            }
            let next_ch = chars[index + 1];
            prev = Some(next_ch);
            current_tokens(&mut root, &mut groups).push(Token::Lit(next_ch));
            index += 2;
            continue;
        }
        if ch == '[' {
            let tokens = current_tokens(&mut root, &mut groups);
            index = parse_class(&chars, index, tokens)?;
            prev = Some(']');
            continue;
        }
        if ch == '*' {
            let in_group = !groups.is_empty();
            let tokens = current_tokens(&mut root, &mut groups);
            let (next_idx, next_prev) = parse_star(&chars, index, tokens, prev, in_group);
            index = next_idx;
            prev = next_prev;
            continue;
        }
        if ch == '?' {
            current_tokens(&mut root, &mut groups).push(Token::Any);
        } else if ch == '{' {
            groups.push((vec![Vec::new()], index));
        } else if ch == ',' && !groups.is_empty() {
            groups.last_mut().expect("open group").0.push(Vec::new());
        } else if ch == '}' {
            let Some((branches, start)) = groups.pop() else {
                return Err(ProjectError::glob_pattern(
                    "'}' closes no brace group: match a literal '}' with '[}]'",
                ));
            };
            let source: String = chars[start..=index].iter().collect();
            check_group(&source, &branches)?;
            current_tokens(&mut root, &mut groups).push(Token::Group(branches));
        } else {
            current_tokens(&mut root, &mut groups).push(Token::Lit(ch));
        }
        prev = Some(ch);
        index += 1;
    }
    if !groups.is_empty() {
        return Err(ProjectError::glob_pattern(
            "unclosed brace group: add the missing '}' or match a literal '{' with '[{]'",
        ));
    }
    Ok(root)
}

fn class_bytes(ranges: &[(char, char)], negated: bool, fold: bool) -> [bool; 256] {
    let mut members = [false; 256];
    let mut low_buf = [0u8; 4];
    let mut high_buf = [0u8; 4];
    for &(low, high) in ranges {
        if low == high {
            for &b in low.encode_utf8(&mut low_buf).as_bytes() {
                members[usize::from(b)] = true;
            }
        } else {
            let lb = low.encode_utf8(&mut low_buf).as_bytes();
            let hb = high.encode_utf8(&mut high_buf).as_bytes();
            for &b in &lb[..lb.len() - 1] {
                members[usize::from(b)] = true;
            }
            let r_lo = lb[lb.len() - 1];
            let r_hi = hb[0];
            if r_lo <= r_hi {
                for b in r_lo..=r_hi {
                    members[usize::from(b)] = true;
                }
            }
            for &b in &hb[1..] {
                members[usize::from(b)] = true;
            }
        }
    }
    if fold {
        for b in b'a'..=b'z' {
            let u = b.to_ascii_uppercase();
            if members[usize::from(b)] || members[usize::from(u)] {
                members[usize::from(b)] = true;
                members[usize::from(u)] = true;
            }
        }
    }
    if negated {
        for m in &mut members {
            *m = !*m;
        }
    }
    members
}

fn admits_slash(tokens: &[Token]) -> bool {
    tokens.iter().any(|tok| match tok {
        Token::Class { ranges, negated } => {
            class_bytes(ranges, *negated, false)[usize::from(SLASH)]
        }
        Token::Group(branches) => branches.iter().any(|b| admits_slash(b)),
        _ => false,
    })
}

fn compile_steps(tokens: &[Token], fold: bool, tables: &mut Vec<[bool; 256]>) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut buf = [0u8; 4];
    for tok in tokens {
        match tok {
            Token::Lit(ch) => {
                let mut lit = ch.encode_utf8(&mut buf).as_bytes().to_vec();
                if fold {
                    lit.make_ascii_lowercase();
                }
                if let Some(Step::Literal(prev)) = steps.last_mut() {
                    prev.extend_from_slice(&lit);
                } else {
                    steps.push(Step::Literal(lit));
                }
            }
            Token::Any => {
                let mut table = [true; 256];
                table[usize::from(SLASH)] = false;
                let idx = intern_table(tables, table);
                steps.push(Step::Byte(idx));
            }
            Token::Class { ranges, negated } => {
                let table = class_bytes(ranges, *negated, fold);
                let idx = intern_table(tables, table);
                steps.push(Step::Byte(idx));
            }
            Token::Star(_) => steps.push(Step::Star),
            Token::Tree { kind, .. } => steps.push(match kind {
                TreeKind::Prefix => Step::Prefix,
                TreeKind::Infix => Step::Infix,
                TreeKind::Suffix => Step::Suffix,
            }),
            Token::Group(branches) => {
                let compiled: Vec<Vec<Step>> = branches
                    .iter()
                    .map(|b| compile_steps(b, fold, tables))
                    .collect();
                if compiled
                    .iter()
                    .all(|b| b.len() == 1 && matches!(b[0], Step::Literal(_)))
                {
                    let lits = compiled
                        .into_iter()
                        .map(|mut b| match b.pop().expect("single") {
                            Step::Literal(v) => v,
                            _ => unreachable!(),
                        })
                        .collect();
                    steps.push(Step::Literals(lits));
                } else {
                    steps.push(Step::Group(compiled));
                }
            }
        }
    }
    steps
}

fn intern_table(tables: &mut Vec<[bool; 256]>, table: [bool; 256]) -> usize {
    if let Some(pos) = tables.iter().position(|t| *t == table) {
        pos
    } else {
        tables.push(table);
        tables.len() - 1
    }
}

fn plain_run_length(tokens: &[Token]) -> usize {
    let mut grouped = false;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok {
            Token::Lit(_) => continue,
            Token::Group(branches)
                if !grouped
                    && branches
                        .iter()
                        .all(|b| b.iter().all(|p| matches!(p, Token::Lit(_)))) =>
            {
                grouped = true;
            }
            _ => return idx,
        }
    }
    tokens.len()
}

fn spellings(tokens: &[Token], fold: bool) -> Vec<Vec<u8>> {
    let mut spelled: Vec<Vec<u8>> = vec![Vec::new()];
    let mut buf = [0u8; 4];
    for tok in tokens {
        let options: Vec<Vec<u8>> = match tok {
            Token::Lit(ch) => vec![ch.encode_utf8(&mut buf).as_bytes().to_vec()],
            Token::Group(branches) => branches
                .iter()
                .map(|branch| {
                    let mut out = Vec::new();
                    for part in branch {
                        if let Token::Lit(ch) = part {
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                    out
                })
                .collect(),
            _ => unreachable!(),
        };
        let mut next = Vec::with_capacity(spelled.len() * options.len());
        for head in &spelled {
            for tail in &options {
                let mut combined = Vec::with_capacity(head.len() + tail.len());
                combined.extend_from_slice(head);
                combined.extend_from_slice(tail);
                next.push(combined);
            }
        }
        spelled = next;
    }
    if fold {
        for item in &mut spelled {
            item.make_ascii_lowercase();
        }
    }
    spelled
}

fn fnmatch_class_char(ch: char) -> String {
    if ch.is_alphanumeric() {
        ch.to_string()
    } else {
        format!("\\{ch}")
    }
}

fn fnmatch_text(tok: &Token, fold: bool) -> Option<String> {
    match tok {
        Token::Lit(ch) => {
            if fold && ch.is_ascii() && ch.is_ascii_alphabetic() {
                Some(format!(
                    "[{}{}]",
                    ch.to_ascii_lowercase(),
                    ch.to_ascii_uppercase()
                ))
            } else if FNMATCH_SPECIAL.contains(*ch) {
                Some(format!("\\{ch}"))
            } else {
                Some(ch.to_string())
            }
        }
        Token::Star(src) | Token::Tree { source: src, .. } => Some(src.clone()),
        Token::Class { ranges, negated } => {
            if *negated || !ranges.iter().all(|(_, hi)| hi.is_ascii()) {
                return None;
            }
            let mut members = BTreeSet::new();
            for &(low, high) in ranges {
                for code in (low as u32)..=(high as u32) {
                    let c = char::from_u32(code).expect("ascii");
                    members.insert(c);
                    if fold && c.is_ascii_alphabetic() {
                        if c.is_ascii_lowercase() {
                            members.insert(c.to_ascii_uppercase());
                        } else {
                            members.insert(c.to_ascii_lowercase());
                        }
                    }
                }
            }
            let mut out = String::from("[");
            for c in members {
                out.push_str(&fnmatch_class_char(c));
            }
            out.push(']');
            Some(out)
        }
        _ => None,
    }
}

fn spelling_extent(tokens: &[Token], fold: bool) -> Option<(usize, usize)> {
    let mut count: usize = 1;
    let mut size: usize = 0;
    for tok in tokens {
        let (options, length) = match tok {
            Token::Group(branches) => {
                let mut opts: usize = 0;
                let mut len: usize = 0;
                for branch in branches {
                    let (bc, bs) = spelling_extent(branch, fold)?;
                    opts = opts.checked_add(bc)?;
                    len = len.checked_add(bs)?;
                }
                (opts, len)
            }
            _ => {
                let text = fnmatch_text(tok, fold)?;
                (1, text.len())
            }
        };
        let new_count = count.checked_mul(options)?;
        let new_size = size
            .checked_mul(options)?
            .checked_add(length.checked_mul(count)?)?;
        count = new_count;
        size = new_size;
    }
    Some((count, size))
}

fn fnmatch_texts(tokens: &[Token], fold: bool) -> Vec<String> {
    let mut texts = vec![String::new()];
    for tok in tokens {
        let options: Vec<String> = match tok {
            Token::Group(branches) => branches
                .iter()
                .flat_map(|b| fnmatch_texts(b, fold))
                .collect(),
            _ => vec![fnmatch_text(tok, fold).expect("checked extent")],
        };
        let mut next = Vec::with_capacity(texts.len() * options.len());
        for head in &texts {
            for tail in &options {
                let mut s = String::with_capacity(head.len() + tail.len());
                s.push_str(head);
                s.push_str(tail);
                next.push(s);
            }
        }
        texts = next;
    }
    texts
}

fn run_steps(
    steps: &[Step],
    mut state: Vec<bool>,
    data: &[u8],
    folded: &[u8],
    tables: &[[bool; 256]],
) -> Vec<bool> {
    let n = data.len();
    for step in steps {
        let mut next = vec![false; n + 1];
        match step {
            Step::Literal(lit) => {
                let l = lit.len();
                for pos in 0..=n {
                    if state[pos] && pos + l <= n && &folded[pos..pos + l] == lit.as_slice() {
                        next[pos + l] = true;
                    }
                }
            }
            Step::Byte(table_idx) => {
                let table = &tables[*table_idx];
                for pos in 0..n {
                    if state[pos] && table[usize::from(data[pos])] {
                        next[pos + 1] = true;
                    }
                }
            }
            Step::Star => {
                let mut carrying = false;
                for pos in 0..=n {
                    if state[pos] {
                        carrying = true;
                    }
                    if carrying {
                        next[pos] = true;
                    }
                    if pos < n && data[pos] == SLASH {
                        carrying = false;
                    }
                }
            }
            Step::Literals(lits) => {
                for lit in lits {
                    let l = lit.len();
                    for pos in 0..=n {
                        if state[pos] && pos + l <= n && &folded[pos..pos + l] == lit.as_slice() {
                            next[pos + l] = true;
                        }
                    }
                }
            }
            Step::Group(branches) => {
                for branch in branches {
                    let res = run_steps(branch, state.clone(), data, folded, tables);
                    for (dst, src) in next.iter_mut().zip(res) {
                        *dst |= src;
                    }
                }
            }
            Step::Prefix => {
                next.copy_from_slice(&state);
                if let Some(min_pos) = state.iter().position(|&b| b) {
                    for pos in min_pos..n {
                        if data[pos] == SLASH {
                            next[pos + 1] = true;
                        }
                    }
                }
            }
            Step::Infix => {
                let mut shifted = vec![false; n + 1];
                for pos in 0..n {
                    if state[pos] && data[pos] == SLASH {
                        shifted[pos + 1] = true;
                    }
                }
                next.copy_from_slice(&shifted);
                if let Some(min_pos) = shifted.iter().position(|&b| b) {
                    for pos in min_pos..n {
                        if data[pos] == SLASH {
                            next[pos + 1] = true;
                        }
                    }
                }
            }
            Step::Suffix => {
                if let Some(first_slash) = (0..n).find(|&pos| state[pos] && data[pos] == SLASH) {
                    for slot in &mut next[(first_slash + 1)..=n] {
                        *slot = true;
                    }
                }
            }
        }
        if !next.iter().any(|&b| b) {
            return next;
        }
        state = next;
    }
    state
}

impl ProjectGlob {
    pub fn compile(glob: &str, case_sensitive: bool) -> ProjectResult<Self> {
        if glob.is_empty() {
            return Err(ProjectError::glob_pattern(
                "empty glob: use '*' to select every file",
            ));
        }
        if glob.starts_with('!') {
            return Err(ProjectError::glob_pattern(
                "a leading '!' would make ripgrep exclude these files instead of selecting them: name the files to select, or match a literal '!' with '\\!'",
            ));
        }
        if glob.starts_with('#') {
            return Err(ProjectError::glob_pattern(
                "a leading '#' makes ripgrep read the glob as a comment and select every file: match a literal '#' with '\\#'",
            ));
        }
        if let Some(last) = glob.chars().next_back() {
            if last.is_whitespace() && !glob.ends_with("\\ ") {
                return Err(ProjectError::glob_pattern(
                    "trailing whitespace is dropped by ripgrep but kept by fd: remove it, or match a trailing space with '\\ '",
                ));
            }
            if last == '/' {
                return Err(ProjectError::glob_pattern(
                    "a trailing '/' selects directories only, never files: use 'dir/**' for the files below a directory",
                ));
            }
        }
        let anchored = glob.contains('/');
        let text = glob.strip_prefix('/').unwrap_or(glob);
        let tokens = parse_tokens(text)?;
        let name_only = !anchored && !admits_slash(&tokens);
        let fold = !case_sensitive;
        let everything = tokens.len() == 1
            && matches!(
                tokens[0],
                Token::Tree {
                    kind: TreeKind::Prefix,
                    ..
                }
            );
        let head = plain_run_length(&tokens);
        let reversed: Vec<Token> = tokens.iter().rev().cloned().collect();
        let tail = plain_run_length(&reversed);
        let prefixes = if head > 0 && (anchored || name_only) {
            spellings(&tokens[..head], fold)
        } else {
            Vec::new()
        };
        let suffixes = if tail > 0 {
            spellings(&tokens[tokens.len() - tail..], fold)
        } else {
            Vec::new()
        };
        let suffix_decides =
            name_only && matches!(tokens.first(), Some(Token::Star(_))) && tail == tokens.len() - 1;
        let mut slash_table = [false; 256];
        slash_table[usize::from(SLASH)] = true;
        let mut tables = vec![slash_table];
        let mut steps = compile_steps(&tokens, fold, &mut tables);
        if !anchored && !name_only {
            steps.insert(0, Step::Prefix);
        }
        Ok(Self {
            glob: glob.to_owned(),
            anchored,
            name_only,
            tokens,
            fold,
            prefixes,
            suffixes,
            suffix_decides,
            everything,
            steps,
            tables,
        })
    }

    pub fn matches_bytes(&self, raw_path: &[u8]) -> bool {
        if self.everything {
            return true;
        }
        let data = if self.name_only {
            match raw_path.iter().rposition(|&b| b == SLASH) {
                Some(idx) => &raw_path[idx + 1..],
                None => raw_path,
            }
        } else {
            raw_path
        };
        let folded_owned;
        let folded: &[u8] = if self.fold {
            folded_owned = data.to_ascii_lowercase();
            &folded_owned
        } else {
            data
        };
        if !self.suffixes.is_empty() && !self.suffixes.iter().any(|s| folded.ends_with(s)) {
            return false;
        }
        if self.suffix_decides {
            return true;
        }
        if !self.prefixes.is_empty() && !self.prefixes.iter().any(|p| folded.starts_with(p)) {
            return false;
        }
        let mut initial = vec![false; data.len() + 1];
        initial[0] = true;
        let final_state = run_steps(&self.steps, initial, data, folded, &self.tables);
        final_state[data.len()]
    }

    pub fn matches(&self, path: &str) -> bool {
        self.matches_bytes(path.as_bytes())
    }

    pub fn grep_includes(&self, argv_budget: usize) -> Option<Vec<String>> {
        if !self.name_only {
            return None;
        }
        let (count, size) = spelling_extent(&self.tokens, self.fold)?;
        let overhead = count.checked_mul("--include=\0".len())?;
        if size.checked_add(overhead)? > argv_budget {
            return None;
        }
        Some(fnmatch_texts(&self.tokens, self.fold))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_basic_and_braces() {
        let g = ProjectGlob::compile("*.{ts,js}", false).unwrap();
        assert!(g.name_only);
        assert!(g.matches("web/ui/a.ts"));
        assert!(g.matches("E.TS"));
        assert!(!g.matches("a.py"));

        let g2 = ProjectGlob::compile("{web/*,x}.ts", false).unwrap();
        assert!(g2.anchored);
        assert!(g2.matches("web/a.ts"));
        assert!(g2.matches("x.ts"));
        assert!(!g2.matches("lib/web/a.ts"));
    }

    #[test]
    fn glob_rejects_malformed() {
        for (pattern, expected_substr) in [
            ("", "empty"),
            ("!*.py", "exclude"),
            ("*.{ts}", "brace"),
            ("[z-a]", "range"),
        ] {
            let err = ProjectGlob::compile(pattern, false)
                .expect_err(&format!("pattern {pattern:?} must be rejected"));
            assert!(
                matches!(err, ProjectError::GlobPattern(ref msg) if msg.to_ascii_lowercase().contains(expected_substr)),
                "unexpected error for {pattern:?}: {err:?}"
            );
        }
    }

    #[test]
    fn glob_grep_includes() {
        let g = ProjectGlob::compile("*.py", false).unwrap();
        assert_eq!(g.grep_includes(1024), Some(vec!["*.[pP][yY]".to_owned()]));
        let cs = ProjectGlob::compile("*.py", true).unwrap();
        assert_eq!(cs.grep_includes(1024), Some(vec!["*.py".to_owned()]));
    }
}
