//! Pure-Rust Git `dir.c` / `wildmatch.c` bytewise ignore coverage engine
//! (`lib/project_mod/tree_index_coverage.py`).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::{ProjectError, ProjectResult};

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const MAX_CACHED_RULES: usize = 8192;

fn is_glob_special(b: u8) -> bool {
    matches!(b, b'*' | b'?' | b'[' | b'\\')
}

pub fn trim_trailing_spaces(line: &[u8]) -> &[u8] {
    if !line.ends_with(b" ") {
        return line;
    }
    let mut last_space: Option<usize> = None;
    let mut i = 0usize;
    let n = line.len();
    while i < n {
        let c = line[i];
        if c == b' ' {
            if last_space.is_none() {
                last_space = Some(i);
            }
        } else if c == b'\\' {
            i += 1;
            if i >= n {
                return line;
            }
            last_space = None;
        } else {
            last_space = None;
        }
        i += 1;
    }
    match last_space {
        None => line,
        Some(pos) => &line[..pos],
    }
}

pub fn pattern_lines(mut data: &[u8]) -> Vec<Vec<u8>> {
    if data.starts_with(UTF8_BOM) {
        data = &data[UTF8_BOM.len()..];
    }
    let mut out = Vec::new();
    for mut line in data.split(|&b| b == b'\n') {
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if let Some(nul) = line.iter().position(|&b| b == 0) {
            line = &line[..nul];
        }
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let trimmed = trim_trailing_spaces(line);
        if !trimmed.is_empty() {
            out.push(trimmed.to_vec());
        }
    }
    out
}

#[derive(Debug, Clone)]
enum BracketItem {
    Byte(u8),
    Range(u8, u8),
    Class(PosixClass),
}

#[derive(Debug, Clone, Copy)]
enum PosixClass {
    Alnum,
    Alpha,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Xdigit,
}

impl PosixClass {
    fn from_bytes(name: &[u8]) -> Option<Self> {
        match name {
            b"alnum" => Some(Self::Alnum),
            b"alpha" => Some(Self::Alpha),
            b"blank" => Some(Self::Blank),
            b"cntrl" => Some(Self::Cntrl),
            b"digit" => Some(Self::Digit),
            b"graph" => Some(Self::Graph),
            b"lower" => Some(Self::Lower),
            b"print" => Some(Self::Print),
            b"punct" => Some(Self::Punct),
            b"space" => Some(Self::Space),
            b"upper" => Some(Self::Upper),
            b"xdigit" => Some(Self::Xdigit),
            _ => None,
        }
    }

    fn matches(self, b: u8, fold: bool) -> bool {
        let check = |c: u8| match self {
            Self::Alnum => c.is_ascii_alphanumeric(),
            Self::Alpha => c.is_ascii_alphabetic(),
            Self::Blank => c == b'\t' || c == b' ',
            Self::Cntrl => c <= 0x1f || c == 0x7f,
            Self::Digit => c.is_ascii_digit(),
            Self::Graph => (0x21..=0x7e).contains(&c),
            Self::Lower => c.is_ascii_lowercase(),
            Self::Print => (0x20..=0x7e).contains(&c),
            Self::Punct => {
                (0x21..=0x2f).contains(&c)
                    || (0x3a..=0x40).contains(&c)
                    || (0x5b..=0x60).contains(&c)
                    || (0x7b..=0x7e).contains(&c)
            }
            Self::Space => matches!(c, b'\t' | b'\n' | b'\r' | b' '),
            Self::Upper => c.is_ascii_uppercase(),
            Self::Xdigit => c.is_ascii_hexdigit(),
        };
        if check(b) {
            return true;
        }
        if fold {
            if b.is_ascii_lowercase() && check(b.to_ascii_uppercase()) {
                return true;
            }
            if b.is_ascii_uppercase() && check(b.to_ascii_lowercase()) {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone)]
enum WmToken {
    Literal(u8),
    AnyNonSlash,
    StarNonSlash,
    StarSlashOpt, // '**/' -> matches empty or anything ending in '/'
    StarAll,      // '**' at end or before '\/'
    Bracket {
        negated: bool,
        items: Vec<BracketItem>,
    },
}

fn parse_bracket(pattern: &[u8], start: usize) -> Option<(WmToken, usize)> {
    let n = pattern.len();
    let mut j = start + 1;
    let negated = j < n && matches!(pattern[j], b'!' | b'^');
    if negated {
        j += 1;
    }
    let mut items = Vec::new();
    let mut previous: Option<u8> = None;
    let mut first = true;
    loop {
        if j >= n {
            return None;
        }
        let c = pattern[j];
        if c == b']' && !first {
            break;
        }
        first = false;
        if c == b'\\' {
            j += 1;
            if j >= n {
                return None;
            }
            let escaped = pattern[j];
            previous = Some(escaped);
            items.push(BracketItem::Byte(escaped));
            j += 1;
        } else if c == b'-' && previous.is_some() && j + 1 < n && pattern[j + 1] != b']' {
            let prev = previous.unwrap();
            let mut high = pattern[j + 1];
            j += 2;
            if high == b'\\' {
                if j >= n {
                    return None;
                }
                high = pattern[j];
                j += 1;
            }
            if prev <= high {
                items.push(BracketItem::Range(prev, high));
            }
            previous = None;
        } else if c == b'[' && j + 1 < n && pattern[j + 1] == b':' {
            let close = pattern[j + 2..]
                .iter()
                .position(|&b| b == b']')
                .map(|off| j + 2 + off)?;
            if close - (j + 2) < 1 || pattern[close - 1] != b':' {
                previous = Some(c);
                items.push(BracketItem::Byte(c));
                j += 1;
                continue;
            }
            let cls = PosixClass::from_bytes(&pattern[j + 2..close - 1])?;
            items.push(BracketItem::Class(cls));
            previous = None;
            j = close + 1;
        } else {
            previous = Some(c);
            items.push(BracketItem::Byte(c));
            j += 1;
        }
    }
    Some((WmToken::Bracket { negated, items }, j + 1))
}

fn compile_wildmatch(pattern: &[u8], pathname: bool) -> Option<Vec<WmToken>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = pattern.len();
    while i < n {
        let c = pattern[i];
        if c == b'\\' {
            if i + 1 >= n {
                return None;
            }
            out.push(WmToken::Literal(pattern[i + 1]));
            i += 2;
        } else if c == b'?' {
            out.push(WmToken::AnyNonSlash);
            i += 1;
        } else if c == b'*' {
            let mut j = i;
            while j < n && pattern[j] == b'*' {
                j += 1;
            }
            let spans = pathname
                && j - i >= 2
                && (i == 0 || pattern[i - 1] == b'/')
                && (j == n
                    || pattern[j] == b'/'
                    || (j + 1 < n && pattern[j] == b'\\' && pattern[j + 1] == b'/'));
            if !spans {
                out.push(WmToken::StarNonSlash);
            } else if j < n && pattern[j] == b'/' {
                out.push(WmToken::StarSlashOpt);
                j += 1;
            } else {
                out.push(WmToken::StarAll);
            }
            i = j;
        } else if c == b'[' {
            let (tok, next_i) = parse_bracket(pattern, i)?;
            out.push(tok);
            i = next_i;
        } else {
            out.push(WmToken::Literal(c));
            i += 1;
        }
    }
    Some(out)
}

fn eq_byte(a: u8, b: u8, fold: bool) -> bool {
    if fold {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

fn bracket_matches(negated: bool, items: &[BracketItem], ch: u8, fold: bool) -> bool {
    if ch == b'/' {
        return false;
    }
    let mut matched = false;
    for item in items {
        match *item {
            BracketItem::Byte(b) => {
                if eq_byte(ch, b, fold) {
                    matched = true;
                    break;
                }
            }
            BracketItem::Range(lo, hi) => {
                if fold {
                    let c_lo = ch.to_ascii_lowercase();
                    let c_hi = ch.to_ascii_uppercase();
                    if (ch >= lo && ch <= hi)
                        || (c_lo >= lo && c_lo <= hi)
                        || (c_hi >= lo && c_hi <= hi)
                    {
                        matched = true;
                        break;
                    }
                } else if ch >= lo && ch <= hi {
                    matched = true;
                    break;
                }
            }
            BracketItem::Class(cls) => {
                if cls.matches(ch, fold) {
                    matched = true;
                    break;
                }
            }
        }
    }
    if negated {
        !matched
    } else {
        matched
    }
}

/// DP-memoized NFA fullmatch for compiled wildmatch tokens (guaranteed O(P * T)).
fn wildmatch_exec(tokens: &[WmToken], text: &[u8], fold: bool) -> bool {
    let m = tokens.len();
    let n = text.len();
    // reachable[pos] = whether we can be at text[pos] after matching tokens[0..k]
    let mut cur = vec![false; n + 1];
    let mut nxt = vec![false; n + 1];
    cur[0] = true;
    for tok in tokens {
        nxt.fill(false);
        match tok {
            WmToken::Literal(b) => {
                for i in 0..n {
                    if cur[i] && eq_byte(text[i], *b, fold) {
                        nxt[i + 1] = true;
                    }
                }
            }
            WmToken::AnyNonSlash => {
                for i in 0..n {
                    if cur[i] && text[i] != b'/' {
                        nxt[i + 1] = true;
                    }
                }
            }
            WmToken::Bracket { negated, items } => {
                for i in 0..n {
                    if cur[i] && bracket_matches(*negated, items, text[i], fold) {
                        nxt[i + 1] = true;
                    }
                }
            }
            WmToken::StarNonSlash => {
                let mut active = false;
                for i in 0..=n {
                    if cur[i] {
                        active = true;
                    }
                    if active {
                        nxt[i] = true;
                    }
                    if i < n && text[i] == b'/' {
                        active = false;
                    }
                }
            }
            WmToken::StarAll => {
                let mut active = false;
                for i in 0..=n {
                    if cur[i] {
                        active = true;
                    }
                    if active {
                        nxt[i] = true;
                    }
                }
            }
            WmToken::StarSlashOpt => {
                // Matches "" or any prefix ending with '/'
                let mut seen_any = false;
                for i in 0..=n {
                    if cur[i] {
                        nxt[i] = true;
                        seen_any = true;
                    }
                    if seen_any && i > 0 && text[i - 1] == b'/' {
                        nxt[i] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut cur, &mut nxt);
        if !cur.iter().any(|&v| v) {
            return false;
        }
    }
    let _ = m;
    cur[n]
}

#[derive(Debug, Clone)]
enum PatternKind {
    Name(Vec<u8>),
    Suffix(Vec<u8>),
    NameWm(Vec<WmToken>),
    Path(Vec<u8>),
    PathWm(Vec<WmToken>),
}

fn compile_pattern(mut line: &[u8]) -> Option<(bool, bool, PatternKind)> {
    let negated = line.starts_with(b"!");
    if negated {
        line = &line[1..];
    }
    let dir_only = line.ends_with(b"/");
    if dir_only {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() {
        return None;
    }
    if !line.contains(&b'/') {
        if !line.iter().any(|&b| is_glob_special(b)) {
            return Some((negated, dir_only, PatternKind::Name(line.to_vec())));
        }
        if line[0] == b'*' && !line[1..].iter().any(|&b| is_glob_special(b)) {
            return Some((negated, dir_only, PatternKind::Suffix(line[1..].to_vec())));
        }
        let wm = compile_wildmatch(line, false)?;
        return Some((negated, dir_only, PatternKind::NameWm(wm)));
    }
    if line.starts_with(b"/") {
        line = &line[1..];
    }
    if !line.iter().any(|&b| is_glob_special(b)) {
        return Some((negated, dir_only, PatternKind::Path(line.to_vec())));
    }
    let wm = compile_wildmatch(line, true)?;
    Some((negated, dir_only, PatternKind::PathWm(wm)))
}

#[derive(Debug, Default)]
struct Selection {
    names: HashMap<Vec<u8>, usize>,
    paths: HashMap<Vec<u8>, usize>,
    suffixes: Vec<(Vec<u8>, usize)>,      // descending by index
    name_wms: Vec<(usize, Vec<WmToken>)>, // descending by index
    path_wms: Vec<(usize, Vec<WmToken>)>, // descending by index
    fold: bool,
}

impl Selection {
    fn new(entries: Vec<(usize, PatternKind)>, fold: bool) -> Self {
        let mut names = HashMap::new();
        let mut paths = HashMap::new();
        let mut suffixes = Vec::new();
        let mut name_wms = Vec::new();
        let mut path_wms = Vec::new();
        for (idx, kind) in entries {
            match kind {
                PatternKind::Name(mut v) => {
                    if fold {
                        v.make_ascii_lowercase();
                    }
                    names.insert(v, idx);
                }
                PatternKind::Path(mut v) => {
                    if fold {
                        v.make_ascii_lowercase();
                    }
                    paths.insert(v, idx);
                }
                PatternKind::Suffix(mut v) => {
                    if fold {
                        v.make_ascii_lowercase();
                    }
                    suffixes.push((v, idx));
                }
                PatternKind::NameWm(wm) => name_wms.push((idx, wm)),
                PatternKind::PathWm(wm) => path_wms.push((idx, wm)),
            }
        }
        suffixes.reverse();
        name_wms.reverse();
        path_wms.reverse();
        Self {
            names,
            paths,
            suffixes,
            name_wms,
            path_wms,
            fold,
        }
    }

    fn last(&self, subject: &[u8], name: &[u8]) -> Option<usize> {
        let mut best: Option<usize> = None;
        if let Some(&idx) = self.names.get(name) {
            best = Some(idx);
        }
        if let Some(&idx) = self.paths.get(subject) {
            if best.map(|b| idx > b).unwrap_or(true) {
                best = Some(idx);
            }
        }
        for (suffix, idx) in &self.suffixes {
            if best.map(|b| *idx <= b).unwrap_or(false) {
                break;
            }
            if name.ends_with(suffix) {
                best = Some(*idx);
                break;
            }
        }
        for (idx, wm) in &self.name_wms {
            if best.map(|b| *idx <= b).unwrap_or(false) {
                break;
            }
            if wildmatch_exec(wm, name, self.fold) {
                best = Some(*idx);
                break;
            }
        }
        for (idx, wm) in &self.path_wms {
            if best.map(|b| *idx <= b).unwrap_or(false) {
                break;
            }
            if wildmatch_exec(wm, subject, self.fold) {
                best = Some(*idx);
                break;
            }
        }
        best
    }
}

#[derive(Debug)]
pub struct RuleList {
    strip: usize,
    fold: bool,
    negated: Vec<bool>,
    files: Selection,
    dirs: Selection,
}

impl RuleList {
    pub fn compile(data: &[u8], strip: usize, fold: bool) -> Self {
        let mut negated = Vec::new();
        let mut file_entries = Vec::new();
        let mut dir_entries = Vec::new();
        for line in pattern_lines(data) {
            let Some((neg, dir_only, kind)) = compile_pattern(&line) else {
                continue;
            };
            let idx = negated.len();
            negated.push(neg);
            if !dir_only {
                file_entries.push((idx, kind.clone()));
            }
            dir_entries.push((idx, kind));
        }
        Self {
            strip,
            fold,
            negated,
            files: Selection::new(file_entries, fold),
            dirs: Selection::new(dir_entries, fold),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.negated.is_empty()
    }

    pub fn len(&self) -> usize {
        self.negated.len()
    }

    pub fn verdict(&self, rel_b: &[u8], name_b: &[u8], is_dir: bool) -> Option<bool> {
        let raw_subject = if self.strip > 0 {
            if self.strip <= rel_b.len() {
                &rel_b[self.strip..]
            } else {
                b""
            }
        } else {
            rel_b
        };
        let sel = if is_dir { &self.dirs } else { &self.files };
        let best = if self.fold {
            let subj_low = raw_subject.to_ascii_lowercase();
            let name_low = name_b.to_ascii_lowercase();
            sel.last(&subj_low, &name_low)
        } else {
            sel.last(raw_subject, name_b)
        };
        best.map(|idx| !self.negated[idx])
    }
}

#[derive(Debug, Default)]
pub struct RuleStore {
    next_id: u64,
    entries: HashMap<u64, RuleList>,
    order: VecDeque<u64>,
}

impl RuleStore {
    pub fn insert(&mut self, rules: RuleList) -> (u64, usize) {
        self.next_id += 1;
        let id = self.next_id;
        let count = rules.len();
        self.entries.insert(id, rules);
        self.order.push_back(id);
        while self.entries.len() > MAX_CACHED_RULES {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            } else {
                break;
            }
        }
        (id, count)
    }

    pub fn verdict_chain(
        &self,
        handles: &[u64],
        rel_b: &[u8],
        name_b: &[u8],
        is_dir: bool,
    ) -> ProjectResult<Option<bool>> {
        for &h in handles {
            let rules = self.entries.get(&h).ok_or_else(|| {
                ProjectError::Value(format!("unknown ignore RuleList handle {h}"))
            })?;
            if let Some(v) = rules.verdict(rel_b, name_b, is_dir) {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    #[allow(clippy::type_complexity)]
    pub fn eval_dir_batch(
        &self,
        gitignore_handles: &[u64],
        dot_ignore_handles: &[u64],
        ignore_dirs: &HashSet<String>,
        tracked_only: bool,
        items: &[(Vec<u8>, Vec<u8>, bool)],
    ) -> ProjectResult<Vec<(Option<bool>, bool)>> {
        let mut out = Vec::with_capacity(items.len());
        for (rel_b, name_b, is_dir) in items {
            let dot = if dot_ignore_handles.is_empty() {
                None
            } else {
                self.verdict_chain(dot_ignore_handles, rel_b, name_b, *is_dir)?
            };
            if dot == Some(true) {
                out.push((Some(true), true));
                continue;
            }
            let in_ignore_dir = *is_dir
                && std::str::from_utf8(name_b)
                    .map(|s| ignore_dirs.contains(s))
                    .unwrap_or(false);
            let git_ex = if dot.is_none() && !tracked_only && !in_ignore_dir {
                self.verdict_chain(gitignore_handles, rel_b, name_b, *is_dir)? == Some(true)
            } else {
                false
            };
            let pruned = tracked_only || in_ignore_dir || (dot.is_none() && git_ex);
            out.push((dot, pruned));
        }
        Ok(out)
    }
}

pub fn decode_b64_bytes(s: &str) -> ProjectResult<Vec<u8>> {
    BASE64
        .decode(s.as_bytes())
        .map_err(|e| ProjectError::Value(format!("invalid base64: {e}")))
}

pub fn git_bool(value: &[u8]) -> bool {
    let trimmed = value
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect::<Vec<u8>>();
    let end = trimmed
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0);
    let lowered = trimmed[..end].to_ascii_lowercase();
    match lowered.as_slice() {
        b"true" | b"yes" | b"on" => true,
        b"false" | b"no" | b"off" | b"" => false,
        other => std::str::from_utf8(other)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .map(|n| n != 0)
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildmatch_and_rulelist_semantics() {
        let rules = RuleList::compile(
            b"\xef\xbb\xbf# comment\n*.log\n!keep.log\nbuild/\n**/foo/bar?.txt\n[[:digit:]]*.dat\n",
            0,
            false,
        );
        assert_eq!(rules.verdict(b"a.log", b"a.log", false), Some(true));
        assert_eq!(rules.verdict(b"keep.log", b"keep.log", false), Some(false));
        assert_eq!(rules.verdict(b"build", b"build", false), None);
        assert_eq!(rules.verdict(b"build", b"build", true), Some(true));
        assert_eq!(
            rules.verdict(b"foo/bar1.txt", b"bar1.txt", false),
            Some(true)
        );
        assert_eq!(
            rules.verdict(b"x/y/foo/barZ.txt", b"barZ.txt", false),
            Some(true)
        );
        assert_eq!(rules.verdict(b"7abc.dat", b"7abc.dat", false), Some(true));
        assert_eq!(rules.verdict(b"abc.dat", b"abc.dat", false), None);
    }

    #[test]
    fn trim_spaces_and_fold() {
        assert_eq!(trim_trailing_spaces(b"foo   "), b"foo");
        assert_eq!(trim_trailing_spaces(b"foo\\   "), b"foo\\ ");
        let rules = RuleList::compile(b"ReadMe.MD\n[a-c].txt\n", 0, true);
        assert_eq!(rules.verdict(b"readme.md", b"readme.md", false), Some(true));
        assert_eq!(rules.verdict(b"B.TXT", b"B.TXT", false), Some(true));
    }
}
